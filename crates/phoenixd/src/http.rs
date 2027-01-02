//! HTTP API router: `/health`, JSON and `postcard` binary RPC, MCP tool dispatch and the
//! Suzaku library API (`/api/*`, implemented in [`crate::api`], [`crate::original`] and
//! [`crate::assistant`]).
//!
//! Every RPC is executed on a blocking worker via [`tokio::task::spawn_blocking`] because
//! [`DaemonState::handle_rpc`] may take the SQLite writer mutex; running it inline would stall
//! the async executor for the duration of the writer critical section. The `/api/*` handlers
//! follow the same rule, because they read the SQLite store and the filesystem.
//!
//! All routes sit behind a browser-hardening guard: a non-loopback `Host` header (DNS
//! rebinding) or cross-origin web `Origin` header is rejected with `403`, and when a bearer
//! token is configured the RPC endpoints require it. Browser extension origins
//! (`chrome-extension://*`, `moz-extension://*`, `safari-web-extension://*`) are allowed on a
//! narrow allowlist (`/health`, `/api/library/info`, `/api/folder/list`, `/api/folder/create`,
//! `/api/item/addFromURL`, `/api/item/addFromURLs`, `/api/item/addBookmark`) with `OPTIONS`
//! preflight and `Access-Control-Allow-Origin` echoing the exact extension origin (unless disabled
//! via `disable_browser_extensions` in `server.json`). On loopback (loopback peer AND loopback
//! `Host`), verified browser extensions can call those allowlisted routes without a manually
//! pasted bearer token (while still validating any supplied `Authorization` header and rejecting
//! invalid tokens with `401`); remote/non-loopback extension requests always require a valid
//! bearer token. Extension requests always run untrusted with `session_id = 0` (so locked folders
//! remain inaccessible), and regular web origins never receive CORS headers or preflight approval.
//! `/rpc/bin` additionally only accepts `postcard` content types, so CORS simple requests cannot
//! reach the decoder.
//!
//! On a loopback listener the read-only `/api/*` routes are guarded by the loopback
//! `Host`/`Origin` check alone, but every mutating route (`POST /api/item/update`,
//! `/api/item/upload`, `/api/item/tags`, `/api/item/comment/*`, the `/api/tag*` writes, the trash routes
//! (`/api/item/moveToTrash`, `restoreFromTrash`, `deletePermanently`, `emptyTrash`),
//! `/api/item/refreshPalette`, `/api/item/refreshThumbnail`, the folder writes
//! (`/api/folder/create`, `rename`, `update`, `move`, `delete`), the Smart Folder writes
//! (`/api/smartFolder/create`, `update`, `delete`), `/api/changeset/apply`,
//! `/api/changeset/undo`, `/api/assistant/chat`),
//! `/rpc`, `/rpc/bin`, `/mcp` and `GET /api/server/pairing` require a bearer token even on
//! loopback, because any local process or browser-reachable port could otherwise write to the
//! library or read the mobile token. In LAN mode (non-loopback listener, only possible together
//! with a bearer token) every `/api/*` route requires one of the configured tokens; only
//! `/health` stays open, and `GET /api/server/pairing` additionally needs a loopback peer and
//! loopback `Host`. `/rpc`, `/rpc/bin`, `/mcp` and `/api/desktop/*` stay local-desktop routes
//! in every mode: they need a loopback peer, a loopback `Host` and the primary per-run token,
//! never the mobile pairing token.
//!
//! A router built without any token ([`build_router`], embedded tests) has nothing to compare
//! against and applies the loopback `Host`/`Origin` guard alone; the daemon binary always
//! configures a token.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use phoenix_protocol::{McpToolCall, McpToolResult, RpcEnvelope, RpcRequest, RpcResponse};
use serde_json::{Value, json};
use tower_http::compression::{
    CompressionLayer, CompressionLevel, Predicate, predicate::SizeAbove,
};

use crate::api::{self, ApiError};
use crate::assistant;
use crate::board_api;
use crate::comment_api;
use crate::folder_api;
use crate::mcp::{dispatch_mcp_tool_with_state, handle_mcp_jsonrpc};
use crate::media_refresh;
use crate::original;
use crate::plugin_store_api;
use crate::rules_api;
use crate::server::{ServerControl, constant_time_eq_bytes as constant_time_eq};
use crate::smart_folder_api;
use crate::state::DaemonState;
use crate::tag_manage_api;
use crate::trash_api;
use crate::video_frame;

/// Largest accepted RPC body (16 MiB), matching the local IPC framing cap.
pub const MAX_RPC_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Minimum JSON response size (in bytes) worth compressing: smaller responses such as `/health`
/// or empty arrays gain nothing after gzip/brotli framing overhead.
const MIN_COMPRESS_BYTES: u16 = 128;

/// Compresses successful `application/json` responses above [`MIN_COMPRESS_BYTES`], skipping
/// binary media, `postcard` RPC, `304 Not Modified`, and byte-range file responses
/// (`Accept-Ranges` / `Content-Range`, including user `.json` files served by `/api/item/original`).
#[derive(Clone, Copy)]
struct JsonCompressionPredicate;

impl Predicate for JsonCompressionPredicate {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        let status = response.status();
        if !status.is_success()
            || status == StatusCode::NO_CONTENT
            || status == StatusCode::PARTIAL_CONTENT
        {
            return false;
        }
        let headers = response.headers();
        if headers.contains_key(header::ACCEPT_RANGES)
            || headers.contains_key(header::CONTENT_RANGE)
        {
            return false;
        }
        let is_json = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("application/json"));
        if !is_json {
            return false;
        }
        SizeAbove::new(MIN_COMPRESS_BYTES).should_compress(response)
    }
}

fn json_compression_layer() -> CompressionLayer<JsonCompressionPredicate> {
    // Quality 4 is the dynamic-HTTP sweet spot for both gzip and brotli: ~85-92% reduction on
    // library JSON without brotli's default level-11 CPU stall on large directories.
    CompressionLayer::new()
        .gzip(true)
        .br(true)
        .quality(CompressionLevel::Precise(4))
        .compress_when(JsonCompressionPredicate)
}

/// `postcard` content type advertised on binary RPC responses.
const POSTCARD_MIME: &str = "application/octet-stream";

/// Content types accepted by `/rpc/bin`; everything else is a browser-simple request.
const POSTCARD_REQUEST_MIMES: [&str; 2] = ["application/octet-stream", "application/x-postcard"];

/// Hostnames that count as loopback for `Host`/`Origin` validation.
const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// Browser extension origin schemes allowed on [`extension_cors_methods`] routes.
const EXTENSION_ORIGIN_PREFIXES: [&str; 3] = [
    "chrome-extension://",
    "moz-extension://",
    "safari-web-extension://",
];

/// Capture and folder-create routes exposed to browser extensions; regular web `Origin` headers
/// (including loopback web pages) are rejected here even on non-preflight requests.
const EXTENSION_CAPTURE_PATHS: [&str; 5] = [
    "/api/folder/create",
    "/api/item/addFromURL",
    "/api/item/addFromURLs",
    "/api/item/addBookmark",
    "/api/item/checkUrls",
];

/// Routes restricted strictly to local loopback peers using ONLY the primary per-run daemon
/// token (never accepted over LAN or with a mobile pairing token). The RPC routes belong here
/// because their handlers run every daemon command without the [`api::Caller`] trust checks
/// the library API applies; paired phones use `/api/*` instead.
const LOCAL_DESKTOP_PATHS: [&str; 16] = [
    "/rpc",
    "/rpc/bin",
    "/mcp",
    "/api/desktop/poll",
    "/api/desktop/result",
    "/api/desktop/command",
    "/api/desktop/disconnect",
    DEVICES_PATH,
    REVOKE_DEVICE_PATH,
    "/api/plugins/sources/add",
    "/api/plugins/sources/refresh",
    "/api/plugins/sources/toggle",
    "/api/plugins/sources/remove",
    "/api/plugins/store/install",
    "/api/plugins/store/uninstall",
    "/api/plugins/store/settings",
];

/// Routes that require the bearer token whenever one is configured.
const AUTH_REQUIRED_PATHS: [&str; 19] = [
    "/api/item/infos",
    "/api/item/check-hashes",
    "/api/item/checkUrls",
    "/api/item/similar",
    "/api/item/scrubPreview",
    "/api/changeset/status",
    "/api/changeset/history",
    "/api/rules/list",
    "/api/rules/preview",
    "/api/plugins/store",
    "/rpc",
    "/rpc/bin",
    "/mcp",
    "/api/desktop/poll",
    "/api/desktop/result",
    "/api/desktop/command",
    "/api/desktop/disconnect",
    DEVICES_PATH,
    REVOKE_DEVICE_PATH,
];

/// Mutating `/api/*` routes: they need a bearer token even on loopback.
const MUTATING_API_PATHS: [&str; 59] = [
    "/api/board/save",
    "/api/board/delete",
    "/api/folder/create",
    "/api/folder/rename",
    "/api/folder/update",
    "/api/folder/move",
    "/api/folder/delete",
    "/api/folder/unlock",
    "/api/folder/lock",
    "/api/item/funscript",
    "/api/item/moveToTrash",
    "/api/item/restoreFromTrash",
    "/api/item/deletePermanently",
    "/api/item/emptyTrash",
    "/api/item/refreshPalette",
    "/api/item/refreshThumbnail",
    "/api/item/setThumbnail",
    "/api/item/resetThumbnail",
    "/api/item/captureFrame",
    "/api/item/comment/add",
    "/api/item/comment/update",
    "/api/item/comment/remove",
    "/api/item/image-edit",
    "/api/item/update",
    "/api/item/batch-update",
    "/api/item/tags",
    "/api/tag",
    "/api/tag/group",
    "/api/tag/parent",
    "/api/tag/delete",
    "/api/tag/rename",
    "/api/tag/merge",
    "/api/tag/group/create",
    "/api/tag/group/update",
    "/api/tag/group/delete",
    "/api/smartFolder/create",
    "/api/smartFolder/update",
    "/api/smartFolder/delete",
    "/api/rules/save",
    "/api/rules/delete",
    "/api/rules/apply",
    "/api/item/update-matching",
    "/api/item/upload",
    "/api/item/upload/stream",
    "/api/item/addFromURL",
    "/api/item/addFromURLs",
    "/api/item/addFromPath",
    "/api/item/addFromPaths",
    "/api/item/addBookmark",
    "/api/changeset/apply",
    "/api/changeset/undo",
    "/api/assistant/chat",
    "/api/plugins/sources/add",
    "/api/plugins/sources/refresh",
    "/api/plugins/sources/toggle",
    "/api/plugins/sources/remove",
    "/api/plugins/store/install",
    "/api/plugins/store/uninstall",
    "/api/plugins/store/settings",
];

/// Route that hands out the mobile pairing token: bearer token plus loopback peer and `Host`.
pub const PAIRING_PATH: &str = "/api/server/pairing";
/// Route that lists paired mobile devices (local desktop only, primary token, no secrets).
pub const DEVICES_PATH: &str = "/api/server/devices";
/// Route that revokes a paired mobile device (local desktop only, primary token).
pub const REVOKE_DEVICE_PATH: &str = "/api/server/devices/revoke";

/// Builds the router with no bearer token; kept for callers that rely on the loopback guard
/// alone (embedded tests, loopback-only deployments).
pub fn build_router(state: DaemonState) -> Router {
    build_router_with_auth(state, None)
}

/// Builds the router without a bearer token, see [`build_router`].
pub fn build_router_with_state(state: DaemonState) -> Router {
    build_router_with_auth(state, None)
}

/// Builds the router, optionally requiring `Authorization: Bearer <token>` on the RPC routes
/// while keeping the strict loopback `Host` guard active.
pub fn build_router_with_auth(state: DaemonState, bearer_token: Option<String>) -> Router {
    build_router_with_policy(state, bearer_token, false)
}

/// Builds the router with explicit bearer-auth and `Host` policies.
///
/// `allow_non_loopback_host` (LAN mode) only takes effect when `bearer_token` is `Some(_)`, so a
/// token-less router can never relax the loopback `Host` guard against DNS rebinding.
/// Regular cross-origin web `Origin` headers are always rejected regardless of this flag.
pub fn build_router_with_policy(
    state: DaemonState,
    bearer_token: Option<String>,
    allow_non_loopback_host: bool,
) -> Router {
    build_router_with_options(
        state,
        RouterOptions {
            bearer_token,
            extra_bearer_tokens: Vec::new(),
            allow_non_loopback_host,
            disable_browser_extensions: false,
            server: None,
            listen_addr: None,
        },
    )
}

/// Everything the router needs beyond the daemon state.
#[derive(Default)]
pub struct RouterOptions {
    /// Primary bearer token (the per-run `rpc.token` or an explicit `--auth-token`).
    pub bearer_token: Option<String>,
    /// Additional accepted tokens, e.g. the persistent mobile token in LAN mode.
    pub extra_bearer_tokens: Vec<String>,
    /// LAN mode: relaxes the `Host` check and requires a token on every `/api/*` route.
    pub allow_non_loopback_host: bool,
    /// When `true`, refuses browser extension `Origin` headers and CORS preflights too.
    pub disable_browser_extensions: bool,
    /// LAN toggle and pairing data behind `GET /api/server/pairing`.
    pub server: Option<Arc<ServerControl>>,
    /// Address the listener is bound to, reported by the pairing route.
    pub listen_addr: Option<SocketAddr>,
}

/// Builds the router from explicit [`RouterOptions`].
pub fn build_router_with_options(state: DaemonState, options: RouterOptions) -> Router {
    let lan_mode = options.allow_non_loopback_host && options.bearer_token.is_some();
    let primary_token: Option<Arc<str>> = options.bearer_token.map(Arc::from);
    let extra_bearer_tokens: Vec<Arc<str>> = if lan_mode {
        options
            .extra_bearer_tokens
            .into_iter()
            .map(Arc::from)
            .collect()
    } else {
        Vec::new()
    };
    let allow_browser_extensions = !options.disable_browser_extensions;
    let guard = RpcGuard {
        primary_token,
        extra_bearer_tokens,
        server: options.server.clone(),
        allow_non_loopback_host: lan_mode,
        allow_browser_extensions,
        state: state.clone(),
    };
    let pairing = PairingContext {
        server: options.server,
        listen_addr: options.listen_addr,
        state: state.clone(),
    };
    Router::new()
        .route("/health", get(health))
        .route("/rpc", post(rpc_json))
        .route("/rpc/bin", post(rpc_binary))
        .route("/mcp", post(mcp_tool))
        .route("/api/application/info", get(api::application_info))
        .route("/api/library/info", get(api::library_info))
        .route("/api/library/history", get(api::library_history))
        .route("/api/folder/list", get(api::folder_list))
        .route(
            "/api/folder/listRecent",
            get(folder_api::folder_list_recent),
        )
        .route("/api/folder/create", post(folder_api::folder_create))
        .route("/api/folder/rename", post(folder_api::folder_rename))
        .route("/api/folder/update", post(folder_api::folder_update))
        .route("/api/folder/move", post(folder_api::folder_move))
        .route("/api/folder/delete", post(folder_api::folder_delete))
        .route("/api/folder/unlock", post(folder_api::folder_unlock))
        .route("/api/folder/lock", post(folder_api::folder_lock))
        .route("/api/item/list", get(api::item_list))
        .route("/api/item/info", get(api::item_info))
        .route(
            "/api/item/infos",
            post(api::item_infos).layer(DefaultBodyLimit::max(api::MAX_BATCH_INFO_BODY_BYTES)),
        )
        .route("/api/item/thumbnail", get(api::item_thumbnail))
        .route("/api/item/scrubPreview", get(video_frame::scrub_preview))
        .route("/api/item/captureFrame", post(video_frame::capture_frame))
        .route("/api/item/original", get(original::item_original))
        .route("/api/item/pdf-info", get(api::item_pdf_info))
        .route("/api/item/pdf-page", get(api::item_pdf_page))
        .route(
            "/api/funscript/pool",
            get(crate::funscript::list_funscript_pool),
        )
        .route(
            "/api/item/funscript",
            get(crate::funscript::item_funscript)
                .post(crate::funscript::set_item_funscript)
                .layer(DefaultBodyLimit::max(
                    crate::funscript::MAX_FUNSCRIPT_POST_BYTES,
                )),
        )
        .route("/api/item/image-edit", post(api::image_edit))
        .route(
            "/api/item/similar",
            post(crate::similar::similar).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/api/item/update", post(api::item_update))
        .route("/api/item/moveToTrash", post(trash_api::move_to_trash))
        .route(
            "/api/item/restoreFromTrash",
            post(trash_api::restore_from_trash),
        )
        .route(
            "/api/item/deletePermanently",
            post(trash_api::delete_permanently),
        )
        .route("/api/item/emptyTrash", post(trash_api::empty_trash))
        .route(
            "/api/item/refreshPalette",
            post(media_refresh::refresh_palette),
        )
        .route(
            "/api/item/refreshThumbnail",
            post(media_refresh::refresh_thumbnail),
        )
        .route(
            "/api/item/setThumbnail",
            post(media_refresh::set_thumbnail)
                .layer(DefaultBodyLimit::max(api::MAX_UPLOAD_BODY_BYTES)),
        )
        .route(
            "/api/item/resetThumbnail",
            post(media_refresh::reset_thumbnail),
        )
        .route("/api/item/comments", get(comment_api::item_comments))
        .route("/api/item/comment/add", post(comment_api::comment_add))
        .route(
            "/api/item/comment/update",
            post(comment_api::comment_update),
        )
        .route(
            "/api/item/comment/remove",
            post(comment_api::comment_remove),
        )
        .route("/api/item/batch-update", post(api::item_batch_update))
        .route("/api/item/tags", post(crate::tag_api::item_tags))
        .route("/api/tag", post(crate::tag_api::tag_create))
        .route("/api/tag/list", get(crate::tag_api::tag_list))
        .route("/api/tag/group", post(crate::tag_api::tag_set_group))
        .route("/api/tag/parent", post(crate::tag_api::tag_set_parent))
        .route("/api/tag/delete", post(crate::tag_api::tag_delete))
        .route("/api/tag/rename", post(tag_manage_api::tag_rename))
        .route("/api/tag/merge", post(tag_manage_api::tag_merge))
        .route("/api/tag/groups", get(tag_manage_api::tag_groups))
        .route(
            "/api/tag/group/create",
            post(tag_manage_api::tag_group_create),
        )
        .route(
            "/api/tag/group/update",
            post(tag_manage_api::tag_group_update),
        )
        .route(
            "/api/tag/group/delete",
            post(tag_manage_api::tag_group_delete),
        )
        .route(
            "/api/smartFolder/list",
            get(smart_folder_api::smart_folder_list),
        )
        .route(
            "/api/smartFolder/create",
            post(smart_folder_api::smart_folder_create).layer(DefaultBodyLimit::max(
                smart_folder_api::MAX_SMART_FOLDER_BODY_BYTES,
            )),
        )
        .route(
            "/api/smartFolder/update",
            post(smart_folder_api::smart_folder_update).layer(DefaultBodyLimit::max(
                smart_folder_api::MAX_SMART_FOLDER_BODY_BYTES,
            )),
        )
        .route(
            "/api/smartFolder/delete",
            post(smart_folder_api::smart_folder_delete).layer(DefaultBodyLimit::max(
                smart_folder_api::MAX_SMART_FOLDER_BODY_BYTES,
            )),
        )
        .route("/api/rules/list", get(rules_api::rules_list))
        .route(
            "/api/rules/save",
            post(rules_api::rules_save)
                .layer(DefaultBodyLimit::max(rules_api::MAX_RULES_BODY_BYTES)),
        )
        .route(
            "/api/rules/delete",
            post(rules_api::rules_delete)
                .layer(DefaultBodyLimit::max(rules_api::MAX_RULES_BODY_BYTES)),
        )
        .route(
            "/api/rules/preview",
            post(rules_api::rules_preview)
                .layer(DefaultBodyLimit::max(rules_api::MAX_RULES_BODY_BYTES)),
        )
        .route(
            "/api/rules/apply",
            post(rules_api::rules_apply)
                .layer(DefaultBodyLimit::max(rules_api::MAX_RULES_BODY_BYTES)),
        )
        .route("/api/board/list", get(board_api::board_list))
        .route(
            "/api/board/save",
            post(board_api::board_save)
                .layer(DefaultBodyLimit::max(board_api::MAX_BOARD_SAVE_BODY_BYTES)),
        )
        .route(
            "/api/board/delete",
            post(board_api::board_delete).layer(DefaultBodyLimit::max(
                board_api::MAX_BOARD_DELETE_BODY_BYTES,
            )),
        )
        .route("/api/item/update-matching", post(api::update_matching))
        .route(
            "/api/item/check-hashes",
            post(api::check_hashes).layer(DefaultBodyLimit::max(api::MAX_CHECK_HASHES_BODY_BYTES)),
        )
        .route(
            "/api/item/checkUrls",
            post(api::check_urls).layer(DefaultBodyLimit::max(api::MAX_CHECK_URLS_BODY_BYTES)),
        )
        .route("/api/item/upload/stream", post(api::item_stream))
        .route(
            "/api/item/upload",
            post(api::item_upload).layer(DefaultBodyLimit::max(api::MAX_UPLOAD_BODY_BYTES)),
        )
        .route(
            "/api/item/addFromURL",
            post(api::capture::add_from_url)
                .layer(DefaultBodyLimit::max(api::MAX_UPLOAD_BODY_BYTES)),
        )
        .route(
            "/api/item/addFromURLs",
            post(api::capture::add_from_urls)
                .layer(DefaultBodyLimit::max(api::MAX_UPLOAD_BODY_BYTES)),
        )
        .route("/api/item/addFromPath", post(api::capture::add_from_path))
        .route("/api/item/addFromPaths", post(api::capture::add_from_paths))
        .route(
            "/api/item/addBookmark",
            post(api::capture::add_bookmark)
                .layer(DefaultBodyLimit::max(api::MAX_UPLOAD_BODY_BYTES)),
        )
        .route("/api/sync/delta", get(api::sync_delta))
        .route("/api/assistant/chat", post(assistant::chat))
        .route("/api/changeset/apply", post(assistant::apply))
        .route("/api/changeset/undo", post(assistant::undo))
        .route("/api/changeset/status", get(api::changeset_status))
        .route("/api/changeset/history", get(api::changeset_history))
        .route("/api/plugins/store", get(plugin_store_api::get_store))
        .route(
            "/api/plugins/sources/add",
            post(plugin_store_api::add_source),
        )
        .route(
            "/api/plugins/sources/refresh",
            post(plugin_store_api::refresh_sources),
        )
        .route(
            "/api/plugins/sources/toggle",
            post(plugin_store_api::toggle_source),
        )
        .route(
            "/api/plugins/sources/remove",
            post(plugin_store_api::remove_source),
        )
        .route(
            "/api/plugins/store/install",
            post(plugin_store_api::install_plugin),
        )
        .route(
            "/api/plugins/store/uninstall",
            post(plugin_store_api::uninstall_plugin),
        )
        .route(
            "/api/plugins/store/settings",
            post(plugin_store_api::update_settings),
        )
        .route("/api/desktop/poll", get(desktop_poll))
        .route("/api/desktop/result", post(desktop_result))
        .route("/api/desktop/command", post(desktop_command))
        .route("/api/desktop/disconnect", post(desktop_disconnect))
        .route(PAIRING_PATH, get(server_pairing).post(set_server_pairing))
        .route(DEVICES_PATH, get(server_devices))
        .route(REVOKE_DEVICE_PATH, post(revoke_server_device))
        .layer(json_compression_layer())
        .layer(middleware::from_fn_with_state(guard, guard_request))
        .layer(Extension(pairing))
        .layer(DefaultBodyLimit::max(MAX_RPC_FRAME_BYTES))
        .with_state(state)
}

/// Per-router guard configuration handed to [`guard_request`].
#[derive(Clone)]
struct RpcGuard {
    /// Primary per-run daemon token (`rpc.token` / `--auth-token`), never a mobile LAN token.
    primary_token: Option<Arc<str>>,
    /// Static extra bearer tokens accepted in LAN mode (used by tests and explicit overrides).
    extra_bearer_tokens: Vec<Arc<str>>,
    /// Dynamic mobile token + paired device registry consulted in LAN mode.
    server: Option<Arc<ServerControl>>,
    allow_non_loopback_host: bool,
    allow_browser_extensions: bool,
    state: DaemonState,
}

impl RpcGuard {
    fn has_auth_configured(&self) -> bool {
        self.primary_token.is_some()
            || !self.extra_bearer_tokens.is_empty()
            || (self.allow_non_loopback_host && self.server.is_some())
    }

    fn matches_primary(&self, token: &str) -> bool {
        self.primary_token
            .as_deref()
            .is_some_and(|expected| constant_time_eq(expected.as_bytes(), token.as_bytes()))
    }

    fn matches_mobile(&self, token: &str) -> bool {
        if !self.allow_non_loopback_host {
            return false;
        }
        let server_match = self
            .server
            .as_ref()
            .is_some_and(|server| server.matches_mobile_token(token));
        let extra_match = self
            .extra_bearer_tokens
            .iter()
            .fold(false, |found, expected| {
                constant_time_eq(expected.as_bytes(), token.as_bytes()) | found
            });
        server_match | extra_match
    }
}

/// What `GET /api/server/pairing` and `/api/server/devices*` need.
#[derive(Clone)]
struct PairingContext {
    server: Option<Arc<ServerControl>>,
    listen_addr: Option<SocketAddr>,
    state: DaemonState,
}

/// Rejects non-loopback `Host`/`Origin` headers (unless non-loopback `Host` is explicitly enabled
/// alongside bearer auth for a non-loopback listener), answers `OPTIONS` preflight for browser
/// extension origins on the narrow capture/folder allowlist, and enforces bearer auth on RPC
/// routes, mutating/pairing `/api/*` routes, non-loopback/remote browser extension `/api/*`
/// requests (while allowing zero-config tokenless loopback browser extensions on the narrow
/// allowlist unless an invalid `Authorization` header is supplied), and every `/api/*` route of a
/// non-loopback listener. Runs before any extractor, so rejected requests never reach the body
/// parser or the daemon state.
async fn guard_request(
    State(guard): State<RpcGuard>,
    mut request: Request,
    next: Next,
) -> Response {
    if !guard.allow_non_loopback_host
        && let Some(host) = request.headers().get(header::HOST)
    {
        let accepted = host.to_str().is_ok_and(is_loopback_host_header);
        if !accepted {
            return RpcHttpError::forbidden("non-loopback Host header rejected").into_response();
        }
    }
    let path = request.uri().path().to_string();
    let path = path.as_str();
    let ext_cors_methods = extension_cors_methods(path);
    let mut extension_cors_origin: Option<HeaderValue> = None;

    if request.headers().get_all(header::ORIGIN).iter().count() > 1 {
        return RpcHttpError::forbidden("multiple Origin headers rejected").into_response();
    }

    if let Some(origin) = request.headers().get(header::ORIGIN) {
        let origin_str = origin.to_str().ok();
        if let Some(value) = origin_str
            && guard.allow_browser_extensions
            && is_extension_origin(value)
        {
            if ext_cors_methods.is_some() {
                extension_cors_origin = Some(origin.clone());
            } else {
                return RpcHttpError::forbidden("cross-origin request rejected").into_response();
            }
        } else if request.method() == axum::http::Method::OPTIONS {
            return RpcHttpError::forbidden("cross-origin preflight rejected").into_response();
        } else if EXTENSION_CAPTURE_PATHS.contains(&path)
            || !origin_str.is_some_and(is_loopback_origin)
        {
            return RpcHttpError::forbidden("cross-origin request rejected").into_response();
        }
    } else if request.method() == axum::http::Method::OPTIONS {
        return apply_corp_header(
            RpcHttpError::forbidden("cross-origin preflight rejected").into_response(),
            None,
        );
    }

    // Reject `Sec-Fetch-Site: cross-site` on non-extension requests so arbitrary websites cannot
    // probe the local daemon via no-CORS `<img>`, `<video>`, or `<script>` subresource requests
    // (which omit `Origin`).
    if extension_cors_origin.is_none()
        && request.headers().get_all("sec-fetch-site").iter().any(|v| {
            v.to_str()
                .is_ok_and(|s| s.trim().eq_ignore_ascii_case("cross-site"))
        })
    {
        return apply_corp_header(
            RpcHttpError::forbidden("cross-site request rejected").into_response(),
            None,
        );
    }

    if request.method() == axum::http::Method::OPTIONS {
        let (Some(origin), Some(allow_methods)) = (extension_cors_origin, ext_cors_methods) else {
            return RpcHttpError::forbidden("cross-origin preflight rejected").into_response();
        };
        if let Some(requested_method) = request.headers().get(header::ACCESS_CONTROL_REQUEST_METHOD)
        {
            let allowed = requested_method.to_str().ok().is_some_and(|method| {
                allow_methods
                    .split(',')
                    .any(|entry| entry.trim().eq_ignore_ascii_case(method.trim()))
            });
            if !allowed {
                return RpcHttpError::forbidden("cross-origin preflight method rejected")
                    .into_response();
            }
        }
        return extension_preflight_response(origin, allow_methods);
    }

    let auth_configured = guard.has_auth_configured();
    if path == "/api/item/similar" && !auth_configured {
        return RpcHttpError::unauthorized("pairing is required for image search").into_response();
    }
    let local_desktop = LOCAL_DESKTOP_PATHS.contains(&path);
    if local_desktop {
        // Even in LAN mode, `/rpc`, `/rpc/bin`, `/mcp`, `/api/desktop/*` and `/api/server/devices*`
        // are strictly loopback-only and refuse non-loopback peers, non-loopback `Host` headers,
        // and mobile LAN tokens.
        if let Some(host) = request.headers().get(header::HOST)
            && !host.to_str().is_ok_and(is_loopback_host_header)
        {
            return RpcHttpError::forbidden("non-loopback Host header rejected on local route")
                .into_response();
        }
        if !peer_is_local(&request, guard.allow_non_loopback_host) {
            return RpcHttpError::forbidden(
                "RPC, MCP, device management and desktop bridge routes are only available from this computer",
            )
            .into_response();
        }
    }
    let auth_header_count = request
        .headers()
        .get_all(header::AUTHORIZATION)
        .iter()
        .count();
    let has_auth_header = auth_header_count > 0;
    let presented_token = if auth_header_count == 1 {
        request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::to_owned)
    } else {
        None
    };
    let primary_match = presented_token
        .as_deref()
        .is_some_and(|token| guard.matches_primary(token));
    let mobile_match = presented_token
        .as_deref()
        .is_some_and(|token| guard.matches_mobile(token));
    let is_local_peer = peer_is_local(&request, guard.allow_non_loopback_host);
    let host_is_loopback = request
        .headers()
        .get(header::HOST)
        .is_none_or(|host| host.to_str().is_ok_and(is_loopback_host_header));
    // The caller is trusted only when it presents the primary per-run token (never a mobile
    // pairing token and never a browser extension origin) from this computer: the tagger and
    // the CLI, not a phone on the LAN or a browser extension.
    let is_extension = extension_cors_origin.is_some();
    let extension_is_loopback = is_extension && is_local_peer && host_is_loopback;
    let trusted = !is_extension && is_local_peer && primary_match;
    // Derive a per-token session id for folder unlocks:
    // - `0` on `/mcp` and for browser extension requests so neither inherits an unlocked folder
    //   session opened by Desktop or Mobile.
    // - `0` for unauthenticated callers (including tokenless routers) so callers never share a
    //   synthetic unlock session without presenting a valid configured bearer token.
    // - If a presented bearer token is invalid/revoked, immediately drop any lingering unlocked
    //   session associated with that token.
    let session_id = if path == "/mcp" || is_extension {
        0
    } else if let Some(ref token) = presented_token {
        if auth_configured && (primary_match | mobile_match) {
            DaemonState::session_id_for_token(token)
        } else {
            guard.state.revoke_token(token);
            0
        }
    } else {
        0
    };
    let caller = api::Caller {
        trusted,
        session_id,
        is_browser_extension: is_extension,
    };
    request.extensions_mut().insert(caller);
    if is_extension {
        // Browser extension auth policy (already restricted to `extension_cors_methods` routes):
        // - Loopback peer + loopback `Host`: accepted tokenlessly when NO `Authorization` header
        //   is supplied. If an `Authorization` header IS supplied, validate it and reject invalid
        //   or malformed tokens with 401.
        // - Non-loopback peer OR non-loopback `Host` (Remote / LAN): every `/api/*` request MUST
        //   carry a valid configured bearer token.
        let token_valid = auth_configured && (primary_match | mobile_match);
        let needs_token = has_auth_header || (!extension_is_loopback && path.starts_with("/api/"));
        if needs_token && !token_valid {
            return apply_extension_cors_headers(
                RpcHttpError::unauthorized("missing or invalid bearer token").into_response(),
                extension_cors_origin.as_ref(),
            );
        }
    } else {
        // In LAN mode the `Host` guard is relaxed, so the bearer token is the only protection left
        // for the library API. Mutations and pairing need the token on loopback too; the pairing
        // route additionally enforces loopback peers itself.
        let lan_guarded = guard.allow_non_loopback_host && path.starts_with("/api/");
        if (requires_bearer_token(path) || lan_guarded) && auth_configured {
            let accepted = if local_desktop {
                primary_match
            } else {
                primary_match | mobile_match
            };
            if !accepted {
                return RpcHttpError::unauthorized("missing or invalid bearer token")
                    .into_response();
            }
        }
    }
    if request.uri().path() == "/rpc/bin" && !is_postcard_content_type(request.headers()) {
        return RpcHttpError::unsupported_media_type(format!(
            "unsupported Content-Type; expected one of {}",
            POSTCARD_REQUEST_MIMES.join(", ")
        ))
        .into_response();
    }
    // Track authenticated mobile companion requests (never primary/local desktop requests, browser
    // extensions, or loopback-only `/api/server/*` control calls) so Desktop Settings can list &
    // revoke paired devices.
    if !is_extension
        && mobile_match
        && !primary_match
        && !path.starts_with("/api/server/")
        && let (Some(server), Some(token)) = (guard.server.clone(), presented_token.as_deref())
    {
        let user_agent = request
            .headers()
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok());
        let device_name = request
            .headers()
            .get("x-suzaku-device-name")
            .or_else(|| request.headers().get("x-device-name"))
            .and_then(|v| v.to_str().ok());
        let device_id = request
            .headers()
            .get("x-suzaku-device-id")
            .and_then(|v| v.to_str().ok());
        let peer_ip = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(peer)| peer.ip());
        if server.record_mobile_activity(token, user_agent, device_name, device_id, peer_ip) {
            tokio::task::spawn_blocking(move || {
                if let Err(error) = server.persist_paired_devices() {
                    tracing::warn!(%error, "could not persist paired_devices.json");
                }
            });
        }
    }
    let response = api::REQUEST_CALLER.scope(caller, next.run(request)).await;
    let response = apply_extension_cors_headers(response, extension_cors_origin.as_ref());
    apply_corp_header(response, extension_cors_origin.as_ref())
}

/// Whether the request's TCP peer is this computer, see [`loopback_peer_allowed`].
fn peer_is_local(request: &Request, lan_mode: bool) -> bool {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    loopback_peer_allowed(peer, lan_mode)
}

/// A known peer must be a loopback address (IPv4-mapped loopback included). Without connect
/// info the peer is unknown: LAN mode fails closed, while a loopback-only listener (embedded
/// tests) can only have loopback peers anyway.
fn loopback_peer_allowed(peer: Option<SocketAddr>, lan_mode: bool) -> bool {
    match peer {
        Some(addr) => addr.ip().to_canonical().is_loopback(),
        None => !lan_mode,
    }
}

/// True for the routes that carry daemon mutations or secrets and must be authenticated even
/// on loopback.
fn requires_bearer_token(path: &str) -> bool {
    AUTH_REQUIRED_PATHS.contains(&path)
        || MUTATING_API_PATHS.contains(&path)
        || path == PAIRING_PATH
}

/// Validates an HTTP `Host` header value, accepting only loopback hostnames.
fn is_loopback_host_header(value: &str) -> bool {
    hostname_from_authority(value).is_some_and(is_loopback_hostname)
}

/// Returns the CORS `Access-Control-Allow-Methods` value for routes reachable by browser
/// extensions, or `None` for every other route (including `/rpc`, `/mcp`, `/api/server/pairing`,
/// folder rename/move/delete, and local-path capture routes).
fn extension_cors_methods(path: &str) -> Option<&'static str> {
    match path {
        "/health" | "/api/library/info" | "/api/folder/list" | "/api/tag/list" => {
            Some("GET, OPTIONS")
        }
        "/api/folder/create"
        | "/api/item/addFromURL"
        | "/api/item/addFromURLs"
        | "/api/item/addBookmark"
        | "/api/item/checkUrls" => Some("POST, OPTIONS"),
        _ => None,
    }
}

/// Validates a browser extension `Origin` header (`chrome-extension://<id>`,
/// `moz-extension://<uuid>`, `safari-web-extension://<uuid>`).
///
/// Rejects whitespace, ports, paths, queries, fragments, userinfo, and any web scheme so the
/// exact value can be echoed safely in `Access-Control-Allow-Origin`.
fn is_extension_origin(value: &str) -> bool {
    let Some(host) = EXTENSION_ORIGIN_PREFIXES
        .iter()
        .find_map(|prefix| value.strip_prefix(prefix))
    else {
        return false;
    };
    !host.is_empty()
        && host.len() <= 128
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Builds a `204 No Content` CORS preflight response for a verified browser extension origin.
fn extension_preflight_response(origin: HeaderValue, allow_methods: &'static str) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(allow_methods),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization, Content-Type"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    headers.insert(
        header::VARY,
        HeaderValue::from_static(
            "Origin, Access-Control-Request-Method, Access-Control-Request-Headers",
        ),
    );
    response
}

/// Adds `Cross-Origin-Resource-Policy: same-origin` on non-extension responses so arbitrary
/// websites cannot load local daemon images/resources via no-CORS `<img>` probes.
fn apply_corp_header(mut response: Response, extension_origin: Option<&HeaderValue>) -> Response {
    if extension_origin.is_none() {
        response.headers_mut().insert(
            header::HeaderName::from_static("cross-origin-resource-policy"),
            HeaderValue::from_static("same-origin"),
        );
    }
    response
}

/// Echoes `Access-Control-Allow-Origin` and `Vary: Origin` on responses to verified browser
/// extension origins only. Regular web origins never receive CORS headers.
fn apply_extension_cors_headers(mut response: Response, origin: Option<&HeaderValue>) -> Response {
    let Some(origin) = origin else {
        return response;
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
    let has_origin_vary = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("origin"));
    if !has_origin_vary {
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }
    response
}

/// Validates a browser `Origin` header: `http(s)://<loopback>` with an optional port.
fn is_loopback_origin(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    hostname_from_authority(authority).is_some_and(is_loopback_hostname)
}

/// Extracts the hostname from a `host[:port]`, `[v6]` or `[v6]:port` authority.
///
/// Returns `None` for malformed input (userinfo, empty host, non-numeric port, bare IPv6
/// without brackets), so callers reject instead of guessing.
fn hostname_from_authority(authority: &str) -> Option<&str> {
    let authority = authority.trim();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if !tail.is_empty() {
            let port = tail.strip_prefix(':')?;
            if !is_ascii_port(port) {
                return None;
            }
        }
        return Some(host);
    }
    match authority.split_once(':') {
        None => Some(authority),
        Some((host, port)) => {
            if host.contains(':') || !is_ascii_port(port) {
                return None;
            }
            Some(host)
        }
    }
}

fn is_ascii_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_loopback_hostname(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    LOOPBACK_HOSTS.contains(&lower.as_str())
}

/// Checks the `/rpc/bin` request content type before any bytes are decoded.
fn is_postcard_content_type(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let essence = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    POSTCARD_REQUEST_MIMES.contains(&essence.as_str())
}

/// Whether a pairing request may be answered: the peer must be a loopback address and the `Host`
/// header (if any) a loopback name. `peer == None` (no connect info) fails closed;
/// `host == Some(None)` is a non-UTF-8 header.
fn pairing_allowed(peer: Option<SocketAddr>, host: Option<Option<&str>>) -> bool {
    let peer_is_loopback = peer.is_some_and(|peer| peer.ip().to_canonical().is_loopback());
    let host_ok = host.is_none_or(|host| host.is_some_and(is_loopback_host_header));
    peer_is_loopback && host_ok
}

/// `GET /api/server/pairing` — the mobile pairing link. [`guard_request`] already demanded a
/// bearer token; on top of that only loopback peers with a loopback `Host` may read it: it
/// contains the mobile bearer token.
async fn server_pairing(
    Extension(context): Extension<PairingContext>,
    request: Request,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    let host = request
        .headers()
        .get(header::HOST)
        .map(|host| host.to_str().ok());
    if !pairing_allowed(peer, host) {
        return ApiError::forbidden("pairing is only available from this computer").into_response();
    }
    let Some(server) = context.server else {
        return api::success(json!({
            "lanEnabled": false,
            "listenAddr": context.listen_addr.map(|addr| addr.to_string()),
            "pairingUri": null,
            "urls": [],
            "tokenPresent": false,
            "pairedDevices": [],
        }))
        .into_response();
    };
    let cached = request.uri().query().is_some_and(|q| {
        q.split('&')
            .any(|pair| pair == "cached=1" || pair == "cached=true")
    });
    let listen = context
        .listen_addr
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], server.port())));
    let info = if cached {
        server.pairing_cached(listen)
    } else {
        match tokio::task::spawn_blocking(move || server.pairing(listen)).await {
            Ok(info) => info,
            Err(error) => {
                return ApiError::internal(format!("pairing worker failed: {error}"))
                    .into_response();
            }
        }
    };
    match serde_json::to_value(info) {
        Ok(value) => api::success(value).into_response(),
        Err(error) => ApiError::internal(error.to_string()).into_response(),
    }
}

/// `POST /api/server/pairing` — toggles LAN access (`{ "lanEnabled": bool }`) from the local
/// desktop app so users never have to hunt for the tray menu. Protected by the bearer token in
/// [`guard_request`] AND loopback peer/`Host` checks via [`pairing_allowed`].
async fn set_server_pairing(
    Extension(context): Extension<PairingContext>,
    request: Request,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    let host = request
        .headers()
        .get(header::HOST)
        .map(|host| host.to_str().ok());
    if !pairing_allowed(peer, host) {
        return ApiError::forbidden("LAN access can only be changed from this computer")
            .into_response();
    }
    let body = match axum::body::to_bytes(request.into_body(), 16 * 1024).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return ApiError::bad_request(format!("failed to read request body: {error}"))
                .into_response();
        }
    };
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return ApiError::bad_request(format!("invalid JSON body: {error}")).into_response();
        }
    };
    let Some(lan_enabled) = parsed
        .get("lanEnabled")
        .or_else(|| parsed.get("lan_enabled"))
        .and_then(Value::as_bool)
    else {
        return ApiError::bad_request("missing boolean field `lanEnabled`").into_response();
    };
    let Some(server) = context.server else {
        return ApiError::internal("LAN server control is unavailable in this daemon mode")
            .into_response();
    };
    let listen = if lan_enabled {
        SocketAddr::from(([0, 0, 0, 0], server.port()))
    } else {
        SocketAddr::from(([127, 0, 0, 1], server.port()))
    };
    let state = context.state;
    match tokio::task::spawn_blocking(move || {
        if !lan_enabled {
            for token in server.all_mobile_tokens() {
                state.revoke_token(&token);
            }
        }
        server.set_lan_enabled(lan_enabled);
        server.pairing(listen)
    })
    .await
    {
        Ok(info) => match serde_json::to_value(info) {
            Ok(value) => api::success(value).into_response(),
            Err(error) => ApiError::internal(error.to_string()).into_response(),
        },
        Err(error) => ApiError::internal(format!("pairing toggle failed: {error}")).into_response(),
    }
}

/// `GET /api/server/devices` — lists paired mobile devices (no tokens or secrets).
/// Restricted to loopback peers with the primary per-run daemon token.
async fn server_devices(
    Extension(context): Extension<PairingContext>,
    request: Request,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    let host = request
        .headers()
        .get(header::HOST)
        .map(|host| host.to_str().ok());
    if !pairing_allowed(peer, host) {
        return ApiError::forbidden("paired device list is only available from this computer")
            .into_response();
    }
    let devices = context
        .server
        .map(|server| server.paired_devices())
        .unwrap_or_default();
    api::success(json!({ "devices": devices })).into_response()
}

/// `POST /api/server/devices/revoke` — revokes a paired mobile device by `{ "id": "..." }`,
/// immediately invalidating its bearer token and any unlocked folder sessions.
/// Restricted to loopback peers with the primary per-run daemon token.
async fn revoke_server_device(
    Extension(context): Extension<PairingContext>,
    request: Request,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    let host = request
        .headers()
        .get(header::HOST)
        .map(|host| host.to_str().ok());
    if !pairing_allowed(peer, host) {
        return ApiError::forbidden("paired devices can only be revoked from this computer")
            .into_response();
    }
    let body = match axum::body::to_bytes(request.into_body(), 16 * 1024).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return ApiError::bad_request(format!("failed to read request body: {error}"))
                .into_response();
        }
    };
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return ApiError::bad_request(format!("invalid JSON body: {error}")).into_response();
        }
    };
    let Some(id) = parsed
        .get("id")
        .or_else(|| parsed.get("deviceId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return ApiError::bad_request("missing non-empty string field `id`").into_response();
    };
    let Some(server) = context.server else {
        return ApiError::internal("device management is unavailable in this daemon mode")
            .into_response();
    };
    let state = context.state;
    match tokio::task::spawn_blocking(move || server.revoke_device(&id)).await {
        Ok(Ok(Some(outcome))) => {
            for token in &outcome.revoked_tokens {
                state.revoke_token(token);
            }
            api::success(json!({
                "revoked": true,
                "revokedIds": outcome.revoked_ids,
                "tokenRotated": outcome.token_rotated,
                "devices": outcome.devices,
            }))
            .into_response()
        }
        Ok(Ok(None)) => ApiError::not_found("paired device not found").into_response(),
        Ok(Err(error)) => {
            ApiError::internal(format!("failed to revoke paired device: {error}")).into_response()
        }
        Err(error) => {
            ApiError::internal(format!("device revoke worker failed: {error}")).into_response()
        }
    }
}

async fn health(State(state): State<DaemonState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "suzakud",
        "version": env!("CARGO_PKG_VERSION"),
        "epoch": state.current_epoch(),
    }))
}

/// `POST /rpc` — one JSON `RpcEnvelope<RpcRequest>` in, one JSON `RpcEnvelope<RpcResponse>` out.
async fn rpc_json(
    State(state): State<DaemonState>,
    Json(envelope): Json<RpcEnvelope<RpcRequest>>,
) -> Response {
    let RpcEnvelope {
        request_id,
        payload,
    } = envelope;
    match run_rpc(state, payload).await {
        Ok(payload) => Json(RpcEnvelope {
            request_id,
            payload,
        })
        .into_response(),
        Err(error) => error.into_response(),
    }
}

/// `POST /rpc/bin` — the same envelope as raw `postcard` bytes in and out, with bodies capped at
/// [`MAX_RPC_FRAME_BYTES`]. The [`guard_request`] layer has already rejected browser-simple
/// content types, so only `postcard` payloads reach the decoder.
async fn rpc_binary(State(state): State<DaemonState>, body: Bytes) -> Response {
    let envelope: RpcEnvelope<RpcRequest> = match postcard::from_bytes(&body) {
        Ok(envelope) => envelope,
        Err(error) => {
            return RpcHttpError::bad_request(format!("malformed postcard request: {error}"))
                .into_response();
        }
    };
    let RpcEnvelope {
        request_id,
        payload,
    } = envelope;
    match run_rpc(state, payload).await {
        Ok(payload) => match postcard::to_allocvec(&RpcEnvelope {
            request_id,
            payload,
        }) {
            Ok(bytes) => (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static(POSTCARD_MIME),
                )],
                bytes,
            )
                .into_response(),
            Err(error) => {
                RpcHttpError::internal(format!("failed to encode postcard response: {error}"))
                    .into_response()
            }
        },
        Err(error) => error.into_response(),
    }
}

/// `POST /mcp` — supports both standard MCP JSON-RPC 2.0 Streamable HTTP (`{"jsonrpc":"2.0",...}`)
/// and direct legacy `McpToolCall` payloads (`{"name":...,"arguments":...}`).
///
/// Dispatches through the stateful MCP dispatcher on the blocking pool so SQLite work never
/// stalls the async runtime.
async fn mcp_tool(State(state): State<DaemonState>, Json(payload): Json<Value>) -> Response {
    let is_jsonrpc = payload.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
    if is_jsonrpc {
        let reply = tokio::task::spawn_blocking(move || handle_mcp_jsonrpc(&state, &payload))
            .await
            .unwrap_or_else(|error| {
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32603,
                        "message": format!("mcp worker failed: {error}")
                    }
                }))
            });
        return match reply {
            Some(body) => (StatusCode::OK, Json(body)).into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        };
    }

    let call: McpToolCall = match serde_json::from_value(payload) {
        Ok(call) => call,
        Err(error) => {
            return RpcHttpError::bad_request(format!("malformed MCP request: {error}"))
                .into_response();
        }
    };
    let result = tokio::task::spawn_blocking(move || dispatch_mcp_tool_with_state(&state, &call))
        .await
        .unwrap_or_else(|error| McpToolResult {
            ok: false,
            payload: json!({
                "error": "internal",
                "detail": format!("mcp worker failed: {error}"),
            }),
        });
    Json(result).into_response()
}

#[derive(serde::Deserialize, Default)]
struct DesktopPollQuery {
    tray: Option<String>,
}

fn parse_desktop_tray_param(raw: Option<&str>) -> Option<bool> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// `GET /api/desktop/poll` — long-polls up to 1.5 s for queued `AppAction` commands so Suzaku
/// Desktop executes external MCP requests with near-zero latency and minimal CPU wakeups.
async fn desktop_poll(
    State(state): State<DaemonState>,
    axum::extract::Query(query): axum::extract::Query<DesktopPollQuery>,
) -> Json<Value> {
    let owns_tray = parse_desktop_tray_param(query.tray.as_deref());
    let commands = state
        .desktop_bridge
        .poll_commands_with_tray(std::time::Duration::from_millis(1500), owns_tray)
        .await;
    let list: Vec<Value> = commands
        .into_iter()
        .map(|(id, action)| json!({ "id": id, "action": action }))
        .collect();
    Json(json!({ "commands": list }))
}

/// `POST /api/desktop/disconnect` — called when Suzaku Desktop exits cleanly so the daemon can
/// immediately switch headless MCP tools and (on Windows) take over the system tray icon.
async fn desktop_disconnect(State(state): State<DaemonState>) -> Json<Value> {
    state.desktop_bridge.disconnect_desktop();
    Json(json!({ "ok": true }))
}

/// `POST /api/desktop/result` — receives the execution result from Suzaku Desktop for a queued command.
async fn desktop_result(State(state): State<DaemonState>, Json(body): Json<Value>) -> Json<Value> {
    let id = body.get("id").and_then(Value::as_str).unwrap_or("");
    let result = body.get("result").cloned().unwrap_or(Value::Null);
    let delivered = state.desktop_bridge.complete(id, result);
    Json(json!({ "ok": delivered }))
}

/// `POST /api/desktop/command` — queues one `AppAction` JSON command for the live Suzaku Desktop
/// window and returns its execution result.
async fn desktop_command(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    let action = body.get("action").cloned().unwrap_or(body);
    let bridge = state.desktop_bridge.clone();
    match tokio::task::spawn_blocking(move || {
        bridge.enqueue_and_wait(action, std::time::Duration::from_secs(8))
    })
    .await
    {
        Ok(Ok(result)) => Json(json!({ "ok": true, "result": result })).into_response(),
        Ok(Err(error)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": error })),
        )
            .into_response(),
        Err(error) => {
            RpcHttpError::internal(format!("desktop bridge worker failed: {error}")).into_response()
        }
    }
}

/// Runs `handle_rpc` on the blocking pool so the writer mutex never blocks the async runtime.
async fn run_rpc(state: DaemonState, request: RpcRequest) -> Result<RpcResponse, RpcHttpError> {
    tokio::task::spawn_blocking(move || state.handle_rpc(request))
        .await
        .map_err(|error| RpcHttpError::internal(format!("rpc worker failed: {error}")))
}

/// Minimal HTTP error carrying a JSON body, so clients see the same shape for every failure.
struct RpcHttpError {
    status: StatusCode,
    message: String,
}

impl RpcHttpError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: message.into(),
        }
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: message.into(),
        }
    }

    fn unsupported_media_type(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }
}

impl IntoResponse for RpcHttpError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "ok": false, "error": self.message })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    async fn spawn_daemon() -> SocketAddr {
        spawn_daemon_with(DaemonState::open_in_memory().expect("open in-memory state")).await
    }

    async fn spawn_daemon_with(state: DaemonState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            axum::serve(listener, build_router(state))
                .await
                .expect("serve router");
        });
        addr
    }

    fn rpc_url(addr: SocketAddr, path: &str) -> String {
        format!("http://{addr}{path}")
    }

    #[test]
    fn local_desktop_peers_must_be_loopback() {
        for peer in ["127.0.0.1:5000", "[::1]:5000", "[::ffff:127.0.0.1]:5000"] {
            let peer: SocketAddr = peer.parse().expect("peer");
            assert!(loopback_peer_allowed(Some(peer), true), "{peer}");
            assert!(loopback_peer_allowed(Some(peer), false), "{peer}");
        }
        for peer in [
            "192.168.1.5:5000",
            "10.0.0.2:5000",
            "100.64.0.7:5000",
            "[fe80::1]:5000",
            "[::ffff:192.168.1.5]:5000",
        ] {
            let peer: SocketAddr = peer.parse().expect("peer");
            assert!(!loopback_peer_allowed(Some(peer), true), "{peer}");
            assert!(!loopback_peer_allowed(Some(peer), false), "{peer}");
        }
        // Unknown peers fail closed in LAN mode only.
        assert!(!loopback_peer_allowed(None, true));
        assert!(loopback_peer_allowed(None, false));
    }

    #[test]
    fn rpc_routes_are_local_desktop_routes() {
        for path in [
            "/rpc",
            "/rpc/bin",
            "/mcp",
            "/api/desktop/command",
            DEVICES_PATH,
            REVOKE_DEVICE_PATH,
        ] {
            assert!(LOCAL_DESKTOP_PATHS.contains(&path), "{path}");
            assert!(requires_bearer_token(path), "{path}");
        }
    }

    #[test]
    fn host_headers_accept_only_loopback_names() {
        for host in [
            "localhost",
            "localhost:47120",
            "LOCALHOST:8080",
            "127.0.0.1",
            "127.0.0.1:47120",
            "[::1]",
            "[::1]:47120",
        ] {
            assert!(is_loopback_host_header(host), "expected loopback: {host}");
        }
        for host in [
            "",
            "evil.example",
            "192.168.1.5:47120",
            "::1",
            "localhost.evil.example",
            "127.0.0.1@evil.example",
            "[::2]:47120",
            "127.0.0.1:not-a-port",
        ] {
            assert!(!is_loopback_host_header(host), "expected rejection: {host}");
        }
    }

    #[test]
    fn origins_accept_only_loopback_schemes() {
        for origin in [
            "http://localhost:3000",
            "http://127.0.0.1:47120",
            "https://[::1]:8443",
            "HTTP://LOCALHOST",
            "https://localhost",
        ] {
            assert!(is_loopback_origin(origin), "expected loopback: {origin}");
        }
        for origin in [
            "null",
            "file://localhost",
            "http://evil.example",
            "https://192.168.0.10",
            "http://localhost.evil.example:3000",
            "http://127.0.0.1.evil.example",
            "http://user@localhost:3000",
        ] {
            assert!(!is_loopback_origin(origin), "expected rejection: {origin}");
        }
    }

    #[test]
    fn binary_rpc_content_type_accepts_only_postcard_mimes() {
        let mut headers = HeaderMap::new();
        assert!(
            !is_postcard_content_type(&headers),
            "missing Content-Type must be rejected"
        );

        for (value, accepted) in [
            ("application/octet-stream", true),
            ("Application/Octet-Stream", true),
            ("application/x-postcard; charset=binary", true),
            ("application/octet-stream;charset=binary", true),
            ("text/plain", false),
            ("application/json", false),
            ("application/x-www-form-urlencoded", false),
            ("multipart/form-data; boundary=x", false),
        ] {
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(value));
            assert_eq!(
                is_postcard_content_type(&headers),
                accepted,
                "Content-Type: {value}"
            );
        }
    }

    /// Every `RpcRequest` variant, so the transport tests prove none is missing on the wire.
    /// Handles and ids point at absent rows on purpose: a typed `RpcResponse::Error` still
    /// proves the request was decoded, dispatched and correlated.
    fn every_request_variant() -> Vec<RpcRequest> {
        use phoenix_core::{ChangeSet, ChangeSetId, ChangeSetState, FolderId, ItemId, Query};
        use phoenix_protocol::{QueryHandle, ThumbRequest, ThumbTier, WindowRequest};

        vec![
            RpcRequest::Ping,
            RpcRequest::GetStats,
            RpcRequest::OpenQuery {
                query: Query::default(),
            },
            RpcRequest::CloseQuery {
                handle: QueryHandle(999),
            },
            RpcRequest::FetchWindow(WindowRequest {
                handle: QueryHandle(999),
                offset: 0,
                limit: 8,
            }),
            RpcRequest::FetchThumbs(ThumbRequest {
                tier: ThumbTier::T0ThumbHash,
                item_ids: vec![ItemId(1)],
            }),
            RpcRequest::GetItem { id: ItemId(999) },
            RpcRequest::ListFolders,
            RpcRequest::GetFolder { id: FolderId(999) },
            RpcRequest::ListTags,
            RpcRequest::ListTagGroups,
            RpcRequest::ApplyChangeSet {
                change_set: ChangeSet {
                    id: ChangeSetId(999),
                    summary: "transport coverage".into(),
                    actor: "test".into(),
                    created_at_ms: 0,
                    state: ChangeSetState::Proposed,
                    ops: Vec::new(),
                },
            },
            RpcRequest::UndoChangeSet {
                id: ChangeSetId(999),
            },
        ]
    }

    #[tokio::test]
    async fn health_reports_service_and_epoch() {
        let addr = spawn_daemon().await;
        let body: Value = reqwest::get(rpc_url(addr, "/health"))
            .await
            .expect("health request")
            .json()
            .await
            .expect("health json");

        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["service"], json!("suzakud"));
        assert_eq!(body["version"], json!(env!("CARGO_PKG_VERSION")));
        assert!(body["epoch"].is_u64());
    }

    #[tokio::test]
    async fn rpc_json_round_trips_ping_and_stats() {
        let addr = spawn_daemon().await;
        let client = reqwest::Client::new();

        let ping = RpcEnvelope {
            request_id: 11,
            payload: RpcRequest::Ping,
        };
        let response: RpcEnvelope<RpcResponse> = client
            .post(rpc_url(addr, "/rpc"))
            .json(&ping)
            .send()
            .await
            .expect("ping request")
            .json()
            .await
            .expect("ping json");
        assert_eq!(response.request_id, 11);
        assert!(matches!(response.payload, RpcResponse::Pong { .. }));

        let stats = RpcEnvelope {
            request_id: 12,
            payload: RpcRequest::GetStats,
        };
        let response: RpcEnvelope<RpcResponse> = client
            .post(rpc_url(addr, "/rpc"))
            .json(&stats)
            .send()
            .await
            .expect("stats request")
            .json()
            .await
            .expect("stats json");
        assert_eq!(response.request_id, 12);
        match response.payload {
            RpcResponse::Stats(stats) => {
                assert_eq!(stats.total_items, 0);
                assert!(stats.epoch > 0);
            }
            other => panic!("expected Stats, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rpc_json_reports_rpc_errors_as_typed_responses() {
        let addr = spawn_daemon().await;
        let request = RpcEnvelope {
            request_id: 3,
            payload: RpcRequest::GetItem {
                id: phoenix_core::ItemId(999),
            },
        };
        let response: RpcEnvelope<RpcResponse> = reqwest::Client::new()
            .post(rpc_url(addr, "/rpc"))
            .json(&request)
            .send()
            .await
            .expect("item request")
            .json()
            .await
            .expect("item json");
        assert_eq!(response.request_id, 3);
        match response.payload {
            RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn every_rpc_variant_travels_over_http() {
        let addr = spawn_daemon().await;
        let client = reqwest::Client::new();

        for (index, payload) in every_request_variant().into_iter().enumerate() {
            let request_id = 1_000 + index as u64;
            let response: RpcEnvelope<RpcResponse> = client
                .post(rpc_url(addr, "/rpc"))
                .json(&RpcEnvelope {
                    request_id,
                    payload: payload.clone(),
                })
                .send()
                .await
                .expect("rpc request")
                .json()
                .await
                .expect("rpc json");
            assert_eq!(
                response.request_id, request_id,
                "request_id lost for {payload:?}"
            );
        }
    }

    #[tokio::test]
    async fn rpc_binary_round_trips_postcard_envelopes() {
        let addr = spawn_daemon().await;
        let ping = RpcEnvelope {
            request_id: 21,
            payload: RpcRequest::Ping,
        };
        let body = postcard::to_allocvec(&ping).expect("encode ping");

        let response = reqwest::Client::new()
            .post(rpc_url(addr, "/rpc/bin"))
            .header(header::CONTENT_TYPE, POSTCARD_MIME)
            .body(body)
            .send()
            .await
            .expect("binary request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some(POSTCARD_MIME)
        );

        let bytes = response.bytes().await.expect("binary body");
        let decoded: RpcEnvelope<RpcResponse> =
            postcard::from_bytes(&bytes).expect("decode response");
        assert_eq!(decoded.request_id, 21);
        assert!(matches!(decoded.payload, RpcResponse::Pong { .. }));
    }

    #[tokio::test]
    async fn rpc_binary_rejects_malformed_bodies() {
        let addr = spawn_daemon().await;
        let response = reqwest::Client::new()
            .post(rpc_url(addr, "/rpc/bin"))
            .header(header::CONTENT_TYPE, POSTCARD_MIME)
            .body(vec![0xff, 0xff, 0xff, 0xff])
            .send()
            .await
            .expect("binary request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn mcp_endpoint_dispatches_json_tool_calls() {
        let addr = spawn_daemon().await;
        let call = McpToolCall {
            name: "search".into(),
            arguments: json!({ "text": "sunset" }),
        };
        let response = reqwest::Client::new()
            .post(rpc_url(addr, "/mcp"))
            .json(&call)
            .send()
            .await
            .expect("mcp request");
        assert_eq!(response.status(), StatusCode::OK);

        let result: McpToolResult = response.json().await.expect("mcp json");
        assert!(!result.ok);
        assert_eq!(result.payload["tool"], json!("search"));
        // No settings file: MCP fails closed before the tool is even looked up.
        assert_eq!(result.payload["error"], json!("disabled"));

        // With MCP allowed, the call reaches the dispatcher, which does not know `search`.
        let dir = tempfile::tempdir().expect("settings dir");
        let settings = dir.path().join("desktop_settings.json");
        std::fs::write(&settings, r#"{ "mcp_enabled": true }"#).expect("write settings");
        let addr = spawn_daemon_with(
            DaemonState::open_in_memory()
                .expect("open in-memory state")
                .with_mcp_settings(settings),
        )
        .await;
        let result: McpToolResult = reqwest::Client::new()
            .post(rpc_url(addr, "/mcp"))
            .json(&call)
            .send()
            .await
            .expect("mcp request")
            .json()
            .await
            .expect("mcp json");
        assert!(!result.ok);
        assert_eq!(result.payload["error"], json!("unsupported"));
    }

    #[test]
    fn pairing_requires_loopback_peer_and_host() {
        let peer = |text: &str| Some(text.parse::<SocketAddr>().expect("addr"));
        assert!(pairing_allowed(
            peer("127.0.0.1:5000"),
            Some(Some("localhost:47120"))
        ));
        assert!(pairing_allowed(peer("[::1]:5000"), None));
        assert!(pairing_allowed(
            peer("[::ffff:127.0.0.1]:5000"),
            Some(Some("127.0.0.1"))
        ));
        assert!(!pairing_allowed(
            peer("192.168.1.20:5000"),
            Some(Some("localhost"))
        ));
        assert!(!pairing_allowed(peer("100.64.1.2:5000"), None));
        assert!(!pairing_allowed(peer("[fe80::1]:5000"), None));
        assert!(!pairing_allowed(
            peer("127.0.0.1:5000"),
            Some(Some("evil.example"))
        ));
        assert!(!pairing_allowed(peer("127.0.0.1:5000"), Some(None)));
        assert!(!pairing_allowed(None, Some(Some("localhost"))));
    }

    #[tokio::test]
    async fn lan_mobile_token_cannot_access_mcp_or_desktop_bridge() {
        let state = DaemonState::open_in_memory().expect("in-memory state");
        let app = build_router_with_options(
            state,
            RouterOptions {
                bearer_token: Some("primary-rpc-secret".to_string()),
                extra_bearer_tokens: vec!["mobile-lan-secret".to_string()],
                allow_non_loopback_host: true,
                server: None,
                listen_addr: None,
                ..RouterOptions::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve");
        });

        let client = reqwest::Client::new();
        // Mobile token works on normal library API...
        let api_ok = client
            .get(format!("http://{addr}/api/library/info"))
            .bearer_auth("mobile-lan-secret")
            .send()
            .await
            .expect("library info");
        assert_eq!(api_ok.status(), StatusCode::OK);

        // ...but is REJECTED on /mcp and /api/desktop/poll!
        let mcp_denied = client
            .post(format!("http://{addr}/mcp"))
            .bearer_auth("mobile-lan-secret")
            .json(&json!({ "name": "phoenix_stats", "arguments": {} }))
            .send()
            .await
            .expect("mcp with mobile token");
        assert_eq!(mcp_denied.status(), StatusCode::UNAUTHORIZED);

        let poll_denied = client
            .get(format!("http://{addr}/api/desktop/poll"))
            .bearer_auth("mobile-lan-secret")
            .send()
            .await
            .expect("poll with mobile token");
        assert_eq!(poll_denied.status(), StatusCode::UNAUTHORIZED);

        // Primary rpc.token from loopback succeeds on /mcp!
        let mcp_ok = client
            .post(format!("http://{addr}/mcp"))
            .bearer_auth("primary-rpc-secret")
            .json(&json!({ "name": "phoenix_stats", "arguments": {} }))
            .send()
            .await
            .expect("mcp with primary token");
        assert_eq!(mcp_ok.status(), StatusCode::OK);
    }

    #[test]
    fn extension_origins_accept_only_browser_extension_schemes() {
        for origin in [
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop",
            "moz-extension://12345678-1234-4123-8123-123456789abc",
            "safari-web-extension://ABCDEF12-3456-4789-ABCD-EF1234567890",
            "chrome-extension://test_ext-1",
        ] {
            assert!(
                is_extension_origin(origin),
                "expected extension origin: {origin}"
            );
        }
        for origin in [
            "",
            "null",
            "https://evil.example",
            "http://localhost:3000",
            "http://127.0.0.1:47120",
            "file://localhost",
            "safari-extension://ABCDEF12-3456-4789-ABCD-EF1234567890",
            "chrome-extension://",
            "moz-extension://",
            "safari-web-extension://",
            "chrome-extension://abcdefghijklmnop/popup.html",
            "chrome-extension://abcdefghijklmnop:47120",
            "chrome-extension://user@abcdefghijklmnop",
            "chrome-extension://abcdefghijklmnop?x=1",
            "chrome-extension://abcdefghijklmnop#frag",
            " chrome-extension://abcdefghijklmnop",
            "chrome-extension://abcdefghijklmnop\r\nX-Injected: 1",
            "CHROME-EXTENSION://abcdefghijklmnop",
        ] {
            assert!(
                !is_extension_origin(origin),
                "expected rejection: {origin:?}"
            );
        }
    }

    async fn spawn_authenticated_daemon(options: RouterOptions) -> (SocketAddr, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp data dir");
        let db_path = dir.path().join("test.db");
        let state = DaemonState::open(&db_path)
            .expect("open test state")
            .with_data_dir(dir.path());
        let app = build_router_with_options(state, options);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve");
        });
        (addr, dir)
    }

    fn tiny_png_data_url() -> String {
        // Minimal 1x1 transparent PNG.
        "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=".to_string()
    }

    fn has_vary_origin(headers: &HeaderMap) -> bool {
        headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("origin"))
    }

    #[tokio::test]
    async fn browser_extension_preflight_and_authenticated_capture_succeed() {
        let token = "ext-capture-secret-token";
        let (addr, _dir) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: Some(token.to_string()),
            ..RouterOptions::default()
        })
        .await;
        let client = reqwest::Client::new();

        let extension_origins = [
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop",
            "moz-extension://12345678-1234-4123-8123-123456789abc",
            "safari-web-extension://ABCDEF12-3456-4789-ABCD-EF1234567890",
        ];

        for (index, origin) in extension_origins.iter().enumerate() {
            // Preflight succeeds on every allowlisted route and echoes exact origin + headers.
            for (path, method, expected_methods) in [
                ("/health", "GET", "GET, OPTIONS"),
                ("/api/library/info", "GET", "GET, OPTIONS"),
                ("/api/folder/list", "GET", "GET, OPTIONS"),
                ("/api/folder/create", "POST", "POST, OPTIONS"),
                ("/api/item/addFromURL", "POST", "POST, OPTIONS"),
                ("/api/item/addFromURLs", "POST", "POST, OPTIONS"),
                ("/api/item/addBookmark", "POST", "POST, OPTIONS"),
            ] {
                let preflight = client
                    .request(reqwest::Method::OPTIONS, rpc_url(addr, path))
                    .header(header::ORIGIN, *origin)
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, method)
                    .header(
                        header::ACCESS_CONTROL_REQUEST_HEADERS,
                        "authorization, content-type",
                    )
                    .send()
                    .await
                    .expect("preflight");
                assert_eq!(
                    preflight.status(),
                    StatusCode::NO_CONTENT,
                    "{origin} OPTIONS {path}"
                );
                assert_eq!(
                    preflight
                        .headers()
                        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                        .and_then(|v| v.to_str().ok()),
                    Some(*origin)
                );
                assert_eq!(
                    preflight
                        .headers()
                        .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                        .and_then(|v| v.to_str().ok()),
                    Some(expected_methods)
                );
                assert_eq!(
                    preflight
                        .headers()
                        .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                        .and_then(|v| v.to_str().ok()),
                    Some("Authorization, Content-Type")
                );
                assert!(
                    has_vary_origin(preflight.headers()),
                    "{origin} OPTIONS {path} must include Vary: Origin"
                );
            }

            // Preflight with an unsupported method is rejected.
            let bad_method = client
                .request(
                    reqwest::Method::OPTIONS,
                    rpc_url(addr, "/api/item/addBookmark"),
                )
                .header(header::ORIGIN, *origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "DELETE")
                .send()
                .await
                .expect("bad method preflight");
            assert_eq!(bad_method.status(), StatusCode::FORBIDDEN);
            assert!(
                bad_method
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none()
            );

            // `/health` stays open without a token and echoes CORS origin.
            let health = client
                .get(rpc_url(addr, "/health"))
                .header(header::ORIGIN, *origin)
                .send()
                .await
                .expect("health");
            assert_eq!(health.status(), StatusCode::OK);
            assert_eq!(
                health
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(*origin)
            );
            assert!(
                has_vary_origin(health.headers()),
                "{origin} GET /health must include Vary: Origin"
            );

            // Authenticated read routes succeed with CORS headers.
            for path in ["/api/library/info", "/api/folder/list"] {
                let res = client
                    .get(rpc_url(addr, path))
                    .header(header::ORIGIN, *origin)
                    .bearer_auth(token)
                    .send()
                    .await
                    .expect("authenticated read");
                assert_eq!(res.status(), StatusCode::OK, "{origin} GET {path}");
                assert_eq!(
                    res.headers()
                        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                        .and_then(|v| v.to_str().ok()),
                    Some(*origin)
                );
                assert!(
                    has_vary_origin(res.headers()),
                    "{origin} GET {path} must include Vary: Origin"
                );
            }

            // Authenticated bookmark capture succeeds.
            let bookmark = client
                .post(rpc_url(addr, "/api/item/addBookmark"))
                .header(header::ORIGIN, *origin)
                .bearer_auth(token)
                .json(&json!({
                    "url": format!("https://example.com/page-{index}"),
                    "name": format!("Example Page {index}"),
                    "tags": ["extension-test"],
                }))
                .send()
                .await
                .expect("bookmark capture");
            assert_eq!(bookmark.status(), StatusCode::OK, "{origin} addBookmark");
            assert_eq!(
                bookmark
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(*origin)
            );
            assert!(has_vary_origin(bookmark.headers()));
            let bookmark_body: Value = bookmark.json().await.expect("bookmark json");
            assert_eq!(bookmark_body["status"], json!("success"));

            // Authenticated single URL capture (`data:` image) succeeds.
            let single = client
                .post(rpc_url(addr, "/api/item/addFromURL"))
                .header(header::ORIGIN, *origin)
                .bearer_auth(token)
                .json(&json!({
                    "url": tiny_png_data_url(),
                    "name": format!("ext-single-{index}"),
                    "website": format!("https://example.com/gallery/{index}"),
                }))
                .send()
                .await
                .expect("single url capture");
            assert_eq!(single.status(), StatusCode::OK, "{origin} addFromURL");
            assert_eq!(
                single
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(*origin)
            );
            assert!(has_vary_origin(single.headers()));
            let single_body: Value = single.json().await.expect("single json");
            assert_eq!(single_body["status"], json!("success"));

            // Authenticated batch URL capture succeeds.
            let batch = client
                .post(rpc_url(addr, "/api/item/addFromURLs"))
                .header(header::ORIGIN, *origin)
                .bearer_auth(token)
                .json(&json!({
                    "items": [
                        {
                            "url": tiny_png_data_url(),
                            "name": format!("ext-batch-{index}"),
                            "website": format!("https://example.com/batch/{index}"),
                        }
                    ]
                }))
                .send()
                .await
                .expect("batch url capture");
            assert_eq!(batch.status(), StatusCode::OK, "{origin} addFromURLs");
            assert_eq!(
                batch
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(*origin)
            );
            assert!(has_vary_origin(batch.headers()));
            let batch_body: Value = batch.json().await.expect("batch json");
            assert_eq!(batch_body["status"], json!("success"));
            assert_eq!(batch_body["data"][0]["status"], json!("success"));
        }
    }

    #[tokio::test]
    async fn browser_extension_loopback_zero_config_invalid_auth_and_route_allowlist() {
        let token = "strict-auth-token";
        let (addr, _dir) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: Some(token.to_string()),
            ..RouterOptions::default()
        })
        .await;
        let client = reqwest::Client::new();
        let origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";

        // Loopback extension succeeds tokenlessly on every allowlisted read & write route.
        for path in ["/health", "/api/library/info", "/api/folder/list"] {
            let ok_get = client
                .get(rpc_url(addr, path))
                .header(header::ORIGIN, origin)
                .send()
                .await
                .expect("loopback tokenless get");
            assert_eq!(ok_get.status(), StatusCode::OK, "tokenless GET {path}");
            assert_eq!(
                ok_get
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(origin)
            );
            assert!(has_vary_origin(ok_get.headers()));
        }

        let created_folder = client
            .post(rpc_url(addr, "/api/folder/create"))
            .header(header::ORIGIN, origin)
            .json(&json!({ "folderName": "ZeroConfigClips" }))
            .send()
            .await
            .expect("loopback tokenless folder create");
        assert_eq!(created_folder.status(), StatusCode::OK);
        assert_eq!(
            created_folder
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(origin)
        );
        let folder_body: Value = created_folder.json().await.expect("folder json");
        assert_eq!(folder_body["status"], json!("success"));
        let created_folder_id = folder_body["data"]["id"]
            .as_str()
            .expect("created folder id")
            .to_string();

        for (path, body) in [
            (
                "/api/item/addFromURL",
                json!({
                    "url": tiny_png_data_url(),
                    "name": "loopback-tokenless-url",
                    "folderId": created_folder_id,
                }),
            ),
            (
                "/api/item/addFromURLs",
                json!({
                    "items": [{ "url": tiny_png_data_url(), "name": "loopback-tokenless-batch" }],
                    "folderId": created_folder_id,
                }),
            ),
            (
                "/api/item/addBookmark",
                json!({
                    "url": "https://example.com/loopback-zero-config",
                    "name": "loopback-tokenless-bm",
                    "folderId": created_folder_id,
                }),
            ),
        ] {
            let ok_post = client
                .post(rpc_url(addr, path))
                .header(header::ORIGIN, origin)
                .json(&body)
                .send()
                .await
                .expect("loopback tokenless post");
            assert_eq!(ok_post.status(), StatusCode::OK, "tokenless POST {path}");
            assert_eq!(
                ok_post
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(origin)
            );
        }

        // Loopback extension STILL gets 401 if it passes a bogus or malformed Authorization header.
        for path in ["/api/library/info", "/api/folder/list"] {
            let wrong = client
                .get(rpc_url(addr, path))
                .header(header::ORIGIN, origin)
                .bearer_auth("wrong-token")
                .send()
                .await
                .expect("wrong-token get");
            assert_eq!(
                wrong.status(),
                StatusCode::UNAUTHORIZED,
                "wrong token GET {path}"
            );
            assert_eq!(
                wrong
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(origin)
            );

            let malformed = client
                .get(rpc_url(addr, path))
                .header(header::ORIGIN, origin)
                .header(header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
                .send()
                .await
                .expect("malformed-auth get");
            assert_eq!(
                malformed.status(),
                StatusCode::UNAUTHORIZED,
                "malformed auth GET {path}"
            );
        }
        for (path, body) in [
            (
                "/api/folder/create",
                json!({ "folderName": "ShouldFailAuth" }),
            ),
            (
                "/api/item/addFromURL",
                json!({ "url": tiny_png_data_url(), "name": "wrong-auth" }),
            ),
            (
                "/api/item/addFromURLs",
                json!({ "items": [{ "url": tiny_png_data_url(), "name": "wrong-auth" }] }),
            ),
            (
                "/api/item/addBookmark",
                json!({ "url": "https://example.com", "name": "wrong-auth" }),
            ),
        ] {
            let wrong = client
                .post(rpc_url(addr, path))
                .header(header::ORIGIN, origin)
                .bearer_auth("wrong-token")
                .json(&body)
                .send()
                .await
                .expect("wrong-token post");
            assert_eq!(
                wrong.status(),
                StatusCode::UNAUTHORIZED,
                "wrong token POST {path}"
            );
        }

        // Non-allowlisted routes reject extension origins with 403 even with a valid primary token.
        for (method, path) in [
            (reqwest::Method::POST, "/rpc"),
            (reqwest::Method::POST, "/mcp"),
            (reqwest::Method::GET, "/api/server/pairing"),
            (reqwest::Method::GET, DEVICES_PATH),
            (reqwest::Method::POST, REVOKE_DEVICE_PATH),
            (reqwest::Method::POST, "/api/item/addFromPath"),
            (reqwest::Method::POST, "/api/item/deletePermanently"),
            (reqwest::Method::POST, "/api/folder/delete"),
            (reqwest::Method::POST, "/api/folder/rename"),
            (reqwest::Method::GET, "/api/item/list"),
        ] {
            let preflight = client
                .request(reqwest::Method::OPTIONS, rpc_url(addr, path))
                .header(header::ORIGIN, origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, method.as_str())
                .send()
                .await
                .expect("disallowed preflight");
            assert_eq!(preflight.status(), StatusCode::FORBIDDEN, "OPTIONS {path}");
            assert!(
                preflight
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none()
            );

            let res = client
                .request(method.clone(), rpc_url(addr, path))
                .header(header::ORIGIN, origin)
                .bearer_auth(token)
                .send()
                .await
                .expect("disallowed route");
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{method} {path}");
            assert!(
                res.headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn regular_web_origins_are_strictly_rejected_for_cors_and_capture() {
        let token = "web-reject-token";
        let (addr, _dir) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: Some(token.to_string()),
            ..RouterOptions::default()
        })
        .await;
        let client = reqwest::Client::new();

        for origin in [
            "https://evil.example",
            "http://localhost:3000",
            "null",
            "file://",
            "file:///tmp/index.html",
        ] {
            // Preflight is strictly rejected on every allowlisted route.
            for (path, method) in [
                ("/health", "GET"),
                ("/api/library/info", "GET"),
                ("/api/folder/list", "GET"),
                ("/api/item/addFromURL", "POST"),
                ("/api/item/addFromURLs", "POST"),
                ("/api/item/addBookmark", "POST"),
            ] {
                let preflight = client
                    .request(reqwest::Method::OPTIONS, rpc_url(addr, path))
                    .header(header::ORIGIN, origin)
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, method)
                    .send()
                    .await
                    .expect("web preflight");
                assert_eq!(
                    preflight.status(),
                    StatusCode::FORBIDDEN,
                    "{origin} OPTIONS {path}"
                );
                assert!(
                    preflight
                        .headers()
                        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                        .is_none(),
                    "{origin} must never receive ACAO"
                );
            }

            // Capture and folder-create routes strictly reject ALL web origins even with a valid bearer token.
            for (path, body) in [
                ("/api/folder/create", json!({ "folderName": "blocked-web" })),
                (
                    "/api/item/addFromURL",
                    json!({ "url": tiny_png_data_url(), "name": "blocked" }),
                ),
                (
                    "/api/item/addFromURLs",
                    json!({ "items": [{ "url": tiny_png_data_url(), "name": "blocked" }] }),
                ),
                (
                    "/api/item/addBookmark",
                    json!({ "url": "https://example.com", "name": "blocked" }),
                ),
            ] {
                let res = client
                    .post(rpc_url(addr, path))
                    .header(header::ORIGIN, origin)
                    .bearer_auth(token)
                    .json(&body)
                    .send()
                    .await
                    .expect("web capture post");
                assert_eq!(res.status(), StatusCode::FORBIDDEN, "{origin} POST {path}");
                assert!(
                    res.headers()
                        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                        .is_none()
                );
            }
        }

        // Non-loopback web origins, `null`, and `file://` are also rejected on GET routes.
        for origin in [
            "https://evil.example",
            "null",
            "file://",
            "file:///tmp/index.html",
        ] {
            for path in ["/health", "/api/library/info", "/api/folder/list"] {
                let res = client
                    .get(rpc_url(addr, path))
                    .header(header::ORIGIN, origin)
                    .bearer_auth(token)
                    .send()
                    .await
                    .expect("web get");
                assert_eq!(res.status(), StatusCode::FORBIDDEN, "{origin} GET {path}");
                assert!(
                    res.headers()
                        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                        .is_none()
                );
            }
        }

        // Even on loopback GET, regular http://localhost:3000 never receives CORS headers.
        let loopback_health = client
            .get(rpc_url(addr, "/health"))
            .header(header::ORIGIN, "http://localhost:3000")
            .send()
            .await
            .expect("loopback health");
        assert!(
            loopback_health
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
    }

    #[tokio::test]
    async fn browser_extensions_can_be_disabled_via_router_options_and_work_in_lan_mode() {
        let client = reqwest::Client::new();
        let origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";

        // Disabled via setting: extension origins are rejected with 403.
        let (disabled_addr, _dir1) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: Some("tok".to_string()),
            disable_browser_extensions: true,
            ..RouterOptions::default()
        })
        .await;
        let preflight = client
            .request(
                reqwest::Method::OPTIONS,
                rpc_url(disabled_addr, "/api/item/addBookmark"),
            )
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .send()
            .await
            .expect("disabled preflight");
        assert_eq!(preflight.status(), StatusCode::FORBIDDEN);
        let post = client
            .post(rpc_url(disabled_addr, "/api/item/addBookmark"))
            .header(header::ORIGIN, origin)
            .bearer_auth("tok")
            .json(&json!({ "url": "https://example.com", "name": "blocked" }))
            .send()
            .await
            .expect("disabled post");
        assert_eq!(post.status(), StatusCode::FORBIDDEN);

        // LAN mode: extension with LAN Host + mobile token succeeds on capture, fails without auth.
        let (lan_addr, _dir2) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: Some("primary-tok".to_string()),
            extra_bearer_tokens: vec!["mobile-tok".to_string()],
            allow_non_loopback_host: true,
            ..RouterOptions::default()
        })
        .await;
        let lan_preflight = client
            .request(
                reqwest::Method::OPTIONS,
                rpc_url(lan_addr, "/api/item/addBookmark"),
            )
            .header(header::HOST, "192.168.1.5:47120")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .send()
            .await
            .expect("lan preflight");
        assert_eq!(lan_preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            lan_preflight
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(origin)
        );

        let lan_unauth = client
            .post(rpc_url(lan_addr, "/api/item/addBookmark"))
            .header(header::HOST, "192.168.1.5:47120")
            .header(header::ORIGIN, origin)
            .json(&json!({ "url": "https://example.com/lan", "name": "lan" }))
            .send()
            .await
            .expect("lan unauth");
        assert_eq!(lan_unauth.status(), StatusCode::UNAUTHORIZED);

        let lan_ok = client
            .post(rpc_url(lan_addr, "/api/item/addBookmark"))
            .header(header::HOST, "192.168.1.5:47120")
            .header(header::ORIGIN, origin)
            .bearer_auth("mobile-tok")
            .json(&json!({ "url": "https://example.com/lan", "name": "lan" }))
            .send()
            .await
            .expect("lan ok");
        assert_eq!(lan_ok.status(), StatusCode::OK);
        assert_eq!(
            lan_ok
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(origin)
        );
        assert!(has_vary_origin(lan_ok.headers()));
    }

    #[tokio::test]
    async fn tokenless_router_allows_loopback_extensions_unless_disabled_and_rejects_multi_origin()
    {
        let client = reqwest::Client::new();
        let ext_origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";

        // A tokenless loopback router allows browser extensions on the strict allowlist unless
        // `disable_browser_extensions: true` is set.
        let (no_auth_addr, _dir_no_auth) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: None,
            ..RouterOptions::default()
        })
        .await;
        let preflight = client
            .request(
                reqwest::Method::OPTIONS,
                rpc_url(no_auth_addr, "/api/item/addBookmark"),
            )
            .header(header::ORIGIN, ext_origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .send()
            .await
            .expect("tokenless preflight");
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(ext_origin)
        );

        for path in ["/health", "/api/library/info", "/api/folder/list"] {
            let get_res = client
                .get(rpc_url(no_auth_addr, path))
                .header(header::ORIGIN, ext_origin)
                .send()
                .await
                .expect("tokenless ext get");
            assert_eq!(get_res.status(), StatusCode::OK, "GET {path}");
        }

        let post_res = client
            .post(rpc_url(no_auth_addr, "/api/item/addBookmark"))
            .header(header::ORIGIN, ext_origin)
            .json(&json!({ "url": "https://example.com", "name": "ok-loopback" }))
            .send()
            .await
            .expect("tokenless ext post");
        assert_eq!(post_res.status(), StatusCode::OK);

        // Passing an invalid Authorization header still fails with 401 on a tokenless router.
        let bad_auth = client
            .get(rpc_url(no_auth_addr, "/api/library/info"))
            .header(header::ORIGIN, ext_origin)
            .bearer_auth("bogus")
            .send()
            .await
            .expect("tokenless bad auth");
        assert_eq!(bad_auth.status(), StatusCode::UNAUTHORIZED);

        // Non-allowlisted routes still return 403 on a tokenless router.
        let denied_rpc = client
            .post(rpc_url(no_auth_addr, "/rpc"))
            .header(header::ORIGIN, ext_origin)
            .json(&json!({}))
            .send()
            .await
            .expect("tokenless rpc");
        assert_eq!(denied_rpc.status(), StatusCode::FORBIDDEN);

        // `disable_browser_extensions: true` blocks extensions even on a tokenless router.
        let (disabled_no_auth_addr, _dir_dis) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: None,
            disable_browser_extensions: true,
            ..RouterOptions::default()
        })
        .await;
        let disabled_res = client
            .get(rpc_url(disabled_no_auth_addr, "/api/library/info"))
            .header(header::ORIGIN, ext_origin)
            .send()
            .await
            .expect("disabled tokenless get");
        assert_eq!(disabled_res.status(), StatusCode::FORBIDDEN);
        assert!(
            disabled_res
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );

        // Requests carrying multiple `Origin` headers must always be rejected with 403 and no CORS headers.
        let (auth_addr, _dir_auth) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: Some("multi-origin-tok".to_string()),
            ..RouterOptions::default()
        })
        .await;
        let mut multi_headers = HeaderMap::new();
        multi_headers.append(header::ORIGIN, HeaderValue::from_static(ext_origin));
        multi_headers.append(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );

        let multi_opt = client
            .request(
                reqwest::Method::OPTIONS,
                rpc_url(auth_addr, "/api/item/addBookmark"),
            )
            .headers(multi_headers.clone())
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .send()
            .await
            .expect("multi-origin preflight");
        assert_eq!(multi_opt.status(), StatusCode::FORBIDDEN);
        assert!(
            multi_opt
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );

        let multi_post = client
            .post(rpc_url(auth_addr, "/api/item/addBookmark"))
            .headers(multi_headers)
            .bearer_auth("multi-origin-tok")
            .json(&json!({ "url": "https://example.com", "name": "blocked" }))
            .send()
            .await
            .expect("multi-origin post");
        assert_eq!(multi_post.status(), StatusCode::FORBIDDEN);
        assert!(
            multi_post
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
    }

    #[tokio::test]
    async fn browser_extension_is_isolated_from_unlocked_folder_sessions() {
        use argon2::password_hash::{PasswordHasher as _, SaltString};

        let dir = tempfile::tempdir().expect("temp data dir");
        let db_path = dir.path().join("vault.db");
        let state = DaemonState::open(&db_path)
            .expect("open state")
            .with_data_dir(dir.path());

        let primary_token = "primary-vault-secret";
        let mobile_token = "mobile-vault-secret";
        let app = build_router_with_options(
            state.clone(),
            RouterOptions {
                bearer_token: Some(primary_token.to_string()),
                extra_bearer_tokens: vec![mobile_token.to_string()],
                allow_non_loopback_host: true,
                ..RouterOptions::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve");
        });

        let client = reqwest::Client::new();

        // Create a folder via the local API and protect it with an Argon2id password.
        let created: Value = client
            .post(rpc_url(addr, "/api/folder/create"))
            .bearer_auth(primary_token)
            .json(&json!({ "folderName": "SecretVault" }))
            .send()
            .await
            .expect("create folder")
            .json()
            .await
            .expect("create folder json");
        let folder_id = created["data"]["id"]
            .as_str()
            .expect("folder id")
            .to_string();
        let numeric_id = created["data"]["numericId"].as_i64().expect("numeric id");

        let salt = SaltString::from_b64("c2FsdHlzYWx0eXNhbHQ").expect("salt");
        let params = argon2::Params::new(1024, 1, 1, None).expect("argon2 params");
        let phc = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password(b"vault-pass", &salt)
            .expect("hash password")
            .to_string();
        {
            let db = state.db.lock().expect("lock db");
            db.conn()
                .execute(
                    "UPDATE folders SET eagle_extra_json = ?1 WHERE id = ?2",
                    rusqlite::params![format!(r#"{{"password":"{phc}"}}"#), numeric_id],
                )
                .expect("set folder password");
        }

        // Unlock the vault with BOTH primary (`rpc.token`) and mobile (`mobile.token`) sessions.
        for tok in [primary_token, mobile_token] {
            let unlock = client
                .post(rpc_url(addr, "/api/folder/unlock"))
                .bearer_auth(tok)
                .json(&json!({ "id": folder_id, "password": "vault-pass" }))
                .send()
                .await
                .expect("unlock vault");
            assert_eq!(unlock.status(), StatusCode::OK);
            let unlock_body: Value = unlock.json().await.expect("unlock json");
            assert_eq!(unlock_body["data"]["isLocked"], json!(false));
        }

        // Seed an image and a bookmark inside the unlocked vault using the non-extension primary session.
        let seed_img = client
            .post(rpc_url(addr, "/api/item/addFromURL"))
            .bearer_auth(primary_token)
            .json(&json!({
                "url": tiny_png_data_url(),
                "name": "vault-pixel",
                "folderId": folder_id,
            }))
            .send()
            .await
            .expect("seed vault image");
        assert_eq!(seed_img.status(), StatusCode::OK);

        let seed_bm = client
            .post(rpc_url(addr, "/api/item/addBookmark"))
            .bearer_auth(primary_token)
            .json(&json!({
                "url": "https://vault.example/secret",
                "name": "vault-bookmark",
                "folderId": folder_id,
            }))
            .send()
            .await
            .expect("seed vault bookmark");
        assert_eq!(seed_bm.status(), StatusCode::OK);

        // Sanity check: the unlocked non-extension session sees the vault unlocked with 2 items.
        let desktop_folders: Value = client
            .get(rpc_url(addr, "/api/folder/list"))
            .bearer_auth(primary_token)
            .send()
            .await
            .expect("desktop folder list")
            .json()
            .await
            .expect("desktop folder list json");
        let desktop_vault = desktop_folders["data"]
            .as_array()
            .expect("folders array")
            .iter()
            .find(|f| f["id"] == json!(folder_id))
            .expect("vault entry");
        assert_eq!(desktop_vault["isLocked"], json!(false));
        assert_eq!(desktop_vault["itemCount"], json!(2));

        // Now verify that an extension origin presenting EITHER unlocked token is fully isolated (`session_id == 0`).
        let ext_origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";
        for tok in [primary_token, mobile_token] {
            for path in ["/api/folder/list", "/api/library/info"] {
                let res = client
                    .get(rpc_url(addr, path))
                    .header(header::ORIGIN, ext_origin)
                    .bearer_auth(tok)
                    .send()
                    .await
                    .expect("ext read");
                assert_eq!(res.status(), StatusCode::OK, "{path}");
                let body: Value = res.json().await.expect("ext read json");
                let folders = if path == "/api/folder/list" {
                    body["data"].as_array().expect("folder list array")
                } else {
                    body["data"]["folders"]
                        .as_array()
                        .expect("library info folders")
                };
                let vault = folders
                    .iter()
                    .find(|f| f["id"] == json!(folder_id))
                    .expect("vault entry");
                assert_eq!(vault["isLocked"], json!(true), "{path} must remain locked");
                assert_eq!(vault["itemCount"], json!(0), "{path} must hide itemCount");
                assert_eq!(
                    vault["recursiveItemCount"],
                    json!(0),
                    "{path} must hide recursiveItemCount"
                );
                assert!(
                    vault["coverItemId"].is_null(),
                    "{path} must hide coverItemId"
                );
            }

            // Creating a subfolder inside the locked vault via extension returns 403.
            let nested_folder = client
                .post(rpc_url(addr, "/api/folder/create"))
                .header(header::ORIGIN, ext_origin)
                .bearer_auth(tok)
                .json(&json!({
                    "folderName": "ext-child-of-vault",
                    "parent": folder_id,
                }))
                .send()
                .await
                .expect("ext create folder under locked parent");
            assert_eq!(nested_folder.status(), StatusCode::FORBIDDEN);

            // Targeting the locked folder directly returns 403 on addFromURL and addBookmark.
            let target_url = client
                .post(rpc_url(addr, "/api/item/addFromURL"))
                .header(header::ORIGIN, ext_origin)
                .bearer_auth(tok)
                .json(&json!({
                    "url": tiny_png_data_url(),
                    "name": "ext-into-vault",
                    "folderId": folder_id,
                }))
                .send()
                .await
                .expect("ext addFromURL locked folder");
            assert_eq!(target_url.status(), StatusCode::FORBIDDEN);

            let target_bm = client
                .post(rpc_url(addr, "/api/item/addBookmark"))
                .header(header::ORIGIN, ext_origin)
                .bearer_auth(tok)
                .json(&json!({
                    "url": "https://vault.example/new-link",
                    "name": "ext-bm-into-vault",
                    "folderId": folder_id,
                }))
                .send()
                .await
                .expect("ext addBookmark locked folder");
            assert_eq!(target_bm.status(), StatusCode::FORBIDDEN);

            // Uploading a file whose hash matches a locked-vault item treats it as a new upload
            // (never returning 403 or the vault item's ID, so vault contents are never revealed).
            let dup_url = client
                .post(rpc_url(addr, "/api/item/addFromURL"))
                .header(header::ORIGIN, ext_origin)
                .bearer_auth(tok)
                .json(&json!({
                    "url": tiny_png_data_url(),
                    "name": "ext-dup-vault-pixel",
                }))
                .send()
                .await
                .expect("ext addFromURL locked duplicate");
            assert_eq!(dup_url.status(), StatusCode::OK);
            let dup_url_body: Value = dup_url.json().await.expect("dup_url json");
            assert_ne!(dup_url_body["data"]["id"], json!("VLTITEM001"));
            assert_eq!(dup_url_body["data"]["folders"], json!([]));

            let dup_bm = client
                .post(rpc_url(addr, "/api/item/addBookmark"))
                .header(header::ORIGIN, ext_origin)
                .bearer_auth(tok)
                .json(&json!({
                    "url": "https://vault.example/secret",
                    "name": "ext-dup-vault-bm",
                }))
                .send()
                .await
                .expect("ext addBookmark locked duplicate");
            assert_eq!(dup_bm.status(), StatusCode::OK);
            let dup_bm_body: Value = dup_bm.json().await.expect("dup_bm json");
            assert_ne!(dup_bm_body["data"]["id"], json!("VLTBM00002"));
            assert_eq!(dup_bm_body["data"]["folders"], json!([]));

            // Batch capture targeting the locked folder fails per-item with locked error, while
            // an unfiled item with the same bytes as a vault item succeeds without revealing it.
            let batch_res = client
                .post(rpc_url(addr, "/api/item/addFromURLs"))
                .header(header::ORIGIN, ext_origin)
                .bearer_auth(tok)
                .json(&json!({
                    "items": [
                        {
                            "url": tiny_png_data_url(),
                            "name": "batch-target-vault",
                            "folderId": folder_id,
                        },
                        {
                            "url": tiny_png_data_url(),
                            "name": "batch-dup-vault",
                        }
                    ]
                }))
                .send()
                .await
                .expect("ext addFromURLs locked");
            assert_eq!(batch_res.status(), StatusCode::OK);
            let batch_body: Value = batch_res.json().await.expect("batch json");
            let entries = batch_body["data"].as_array().expect("batch entries");
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0]["status"], json!("error"));
            assert_eq!(entries[0]["error"], json!(api::FORBID_LOCKED_FOLDER));
            assert_eq!(entries[1]["status"], json!("success"));
            assert_ne!(entries[1]["data"]["id"], json!("VLTITEM001"));
        }
    }

    #[tokio::test]
    async fn remote_peer_extension_always_requires_bearer_token_even_with_loopback_host() {
        let dir = tempfile::tempdir().expect("temp data dir");
        let db_path = dir.path().join("remote.db");
        let state = DaemonState::open(&db_path)
            .expect("open state")
            .with_data_dir(dir.path());
        let remote_peer: SocketAddr = "192.168.1.42:54321".parse().expect("remote peer");
        let app = build_router_with_options(
            state,
            RouterOptions {
                bearer_token: Some("primary-remote-tok".to_string()),
                extra_bearer_tokens: vec!["mobile-remote-tok".to_string()],
                allow_non_loopback_host: true,
                ..RouterOptions::default()
            },
        )
        .layer(middleware::from_fn(
            move |mut req: Request, next: Next| async move {
                req.extensions_mut().insert(ConnectInfo(remote_peer));
                next.run(req).await
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let client = reqwest::Client::new();
        let origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";

        // Even if a remote peer spoofs `Host: 127.0.0.1:47120`, tokenless access MUST fail with 401.
        let unauth_resp = client
            .get(rpc_url(addr, "/api/library/info"))
            .header(header::HOST, "127.0.0.1:47120")
            .header(header::ORIGIN, origin)
            .send()
            .await
            .expect("remote unauth");
        assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

        // With a valid mobile bearer token, the remote extension succeeds (and can create folders).
        let auth_resp = client
            .post(rpc_url(addr, "/api/folder/create"))
            .header(header::HOST, "192.168.1.5:47120")
            .header(header::ORIGIN, origin)
            .bearer_auth("mobile-remote-tok")
            .json(&json!({ "folderName": "RemoteExtFolder" }))
            .send()
            .await
            .expect("remote auth");
        assert_eq!(auth_resp.status(), StatusCode::OK);

        // Reverse-proxy / Tailscale Serve safety: even when the TCP peer IS loopback in LAN mode,
        // a non-loopback `Host` header MUST still require a valid bearer token (401 without one).
        let (lan_loopback_addr, _lan_dir) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: Some("primary-proxy-tok".to_string()),
            extra_bearer_tokens: vec!["mobile-proxy-tok".to_string()],
            allow_non_loopback_host: true,
            ..RouterOptions::default()
        })
        .await;
        let proxied_get = client
            .get(rpc_url(lan_loopback_addr, "/api/library/info"))
            .header(header::HOST, "192.168.1.5:47120")
            .header(header::ORIGIN, origin)
            .send()
            .await
            .expect("proxied loopback get");
        assert_eq!(proxied_get.status(), StatusCode::UNAUTHORIZED);

        let proxied_create = client
            .post(rpc_url(lan_loopback_addr, "/api/folder/create"))
            .header(header::HOST, "192.168.1.5:47120")
            .header(header::ORIGIN, origin)
            .json(&json!({ "folderName": "ProxiedNoAuth" }))
            .send()
            .await
            .expect("proxied loopback folder create");
        assert_eq!(proxied_create.status(), StatusCode::UNAUTHORIZED);

        let proxied_ok = client
            .post(rpc_url(lan_loopback_addr, "/api/folder/create"))
            .header(header::HOST, "192.168.1.5:47120")
            .header(header::ORIGIN, origin)
            .bearer_auth("mobile-proxy-tok")
            .json(&json!({ "folderName": "ProxiedWithAuth" }))
            .send()
            .await
            .expect("proxied loopback folder create auth");
        assert_eq!(proxied_ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn browser_extension_writes_obey_read_only_mode_and_accept_png_jpeg_webp_data_urls() {
        use base64::Engine as _;

        // 1) Read-Only Mode blocks all loopback extension writes with 423 Locked.
        let ro_dir = tempfile::tempdir().expect("ro dir");
        let settings_path = ro_dir.path().join("desktop_settings.json");
        std::fs::write(&settings_path, r#"{ "read_only_mode": true }"#).expect("write settings");
        let ro_state = DaemonState::open(&ro_dir.path().join("ro.db"))
            .expect("open ro db")
            .with_data_dir(ro_dir.path())
            .with_mcp_settings(settings_path);
        let ro_app = build_router_with_options(
            ro_state,
            RouterOptions {
                bearer_token: Some("ro-tok".to_string()),
                ..RouterOptions::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let ro_addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(
                listener,
                ro_app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve");
        });

        let client = reqwest::Client::new();
        let origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";
        for (path, body) in [
            ("/api/folder/create", json!({ "folderName": "BlockedRO" })),
            (
                "/api/item/addFromURL",
                json!({ "url": tiny_png_data_url(), "name": "ro-img" }),
            ),
            (
                "/api/item/addFromURLs",
                json!({ "items": [{ "url": tiny_png_data_url(), "name": "ro-batch" }] }),
            ),
            (
                "/api/item/addBookmark",
                json!({ "url": "https://example.com/ro", "name": "ro-bm" }),
            ),
        ] {
            let res = client
                .post(rpc_url(ro_addr, path))
                .header(header::ORIGIN, origin)
                .json(&body)
                .send()
                .await
                .expect("ro extension write");
            assert_eq!(res.status(), StatusCode::LOCKED, "RO POST {path}");
        }

        // 2) `addFromURL` accepts PNG, JPEG, and WebP data URLs cleanly on loopback without a token.
        let (addr, _dir) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: Some("media-tok".to_string()),
            ..RouterOptions::default()
        })
        .await;

        let mut img = image::RgbaImage::new(2, 2);
        for pixel in img.pixels_mut() {
            *pixel = image::Rgba([224, 90, 63, 255]);
        }
        let dyn_img = image::DynamicImage::ImageRgba8(img);

        let mut png_bytes = std::io::Cursor::new(Vec::new());
        dyn_img
            .write_to(&mut png_bytes, image::ImageFormat::Png)
            .expect("encode png");
        let mut jpeg_bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(dyn_img.to_rgb8())
            .write_to(&mut jpeg_bytes, image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        let mut webp_bytes = std::io::Cursor::new(Vec::new());
        dyn_img
            .write_to(&mut webp_bytes, image::ImageFormat::WebP)
            .expect("encode webp");

        for (label, mime, expected_ext, bytes) in [
            ("png", "image/png", "png", png_bytes.into_inner()),
            ("jpeg", "image/jpeg", "jpg", jpeg_bytes.into_inner()),
            ("webp", "image/webp", "webp", webp_bytes.into_inner()),
        ] {
            let data_url = format!(
                "data:{mime};base64,{}",
                base64::engine::general_purpose::STANDARD.encode(&bytes)
            );
            let res = client
                .post(rpc_url(addr, "/api/item/addFromURL"))
                .header(header::ORIGIN, origin)
                .json(&json!({
                    "url": data_url,
                    "name": format!("ext-shot-{label}"),
                    "website": format!("https://example.com/shot/{label}"),
                }))
                .send()
                .await
                .expect("data url upload");
            assert_eq!(res.status(), StatusCode::OK, "addFromURL {label}");
            let body: Value = res.json().await.expect("data url json");
            assert_eq!(body["status"], json!("success"));
            assert_eq!(body["data"]["ext"], json!(expected_ext));
        }

        // 3) Verify `/api/item/addFromURL` allows bodies larger than `MAX_RPC_FRAME_BYTES` (16 MiB)
        // up to `MAX_UPLOAD_BODY_BYTES` (64 MiB) for large Retina / full-page PNG/JPEG data URLs.
        let large_padding = "A".repeat(17 * 1024 * 1024);
        let large_res = client
            .post(rpc_url(addr, "/api/item/addFromURL"))
            .header(header::ORIGIN, origin)
            .json(&json!({
                "url": format!("data:image/png;base64,{large_padding}"),
                "name": "large-retina-check",
            }))
            .send()
            .await
            .expect("large data url check");
        assert_ne!(
            large_res.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "17 MiB addFromURL body must not hit the 16 MiB RPC frame limit"
        );
    }

    #[tokio::test]
    async fn check_hashes_and_stream_tags_route_behaviour() {
        let token = "backup-check-tok";
        let (addr, _dir) = spawn_authenticated_daemon(RouterOptions {
            bearer_token: Some(token.to_string()),
            ..RouterOptions::default()
        })
        .await;
        let client = reqwest::Client::new();
        let auth = format!("Bearer {token}");

        // 1) Requires auth when bearer token is configured.
        let unauth = client
            .post(rpc_url(addr, "/api/item/check-hashes"))
            .json(&json!({ "hashes": [] }))
            .send()
            .await
            .expect("unauth check-hashes");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let directory: Value = client
            .get(rpc_url(addr, "/api/library/info?mobile=1"))
            .header(header::AUTHORIZATION, &auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let expected_id = directory["data"]["backupLibraryId"].as_str().unwrap();
        // 2) Create a folder to test folderId + tags routing on /api/item/upload/stream.
        let folder_res = client
            .post(rpc_url(addr, "/api/folder/create"))
            .header(header::AUTHORIZATION, &auth)
            .json(&json!({ "folderName": "Camera Roll" }))
            .send()
            .await
            .expect("create folder");
        assert_eq!(folder_res.status(), StatusCode::OK);
        let folder_json: Value = folder_res.json().await.expect("folder json");
        let folder_id = folder_json["data"]["id"]
            .as_str()
            .expect("folder id")
            .to_string();

        // Build two distinct valid PNG payloads.
        let make_png = |rgba: [u8; 4]| {
            let mut img = image::RgbaImage::new(2, 2);
            for pixel in img.pixels_mut() {
                *pixel = image::Rgba(rgba);
            }
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut buf, image::ImageFormat::Png)
                .expect("encode png");
            buf.into_inner()
        };
        let active_bytes = make_png([10, 20, 30, 255]);
        let trashed_bytes = make_png([200, 100, 50, 255]);
        let active_hash = blake3::hash(&active_bytes).to_hex().to_string();
        let trashed_hash = blake3::hash(&trashed_bytes).to_hex().to_string();
        let missing_hash = blake3::hash(b"not-uploaded-yet").to_hex().to_string();

        // 3) Stream-upload active_bytes with folderId + tags + X-Suzaku-Blake3.
        let stream_url = format!(
            "{}?filename=IMG_0001.png&mimeType=image%2Fpng&folderId={}&tags=camera-backup,phone",
            rpc_url(addr, "/api/item/upload/stream"),
            folder_id
        );
        let up1 = client
            .post(&stream_url)
            .header(header::AUTHORIZATION, &auth)
            .header("x-suzaku-backup-library", expected_id)
            .header("x-suzaku-blake3", &active_hash)
            .body(active_bytes)
            .send()
            .await
            .expect("stream upload 1");
        assert_eq!(up1.status(), StatusCode::OK);
        let up1_json: Value = up1.json().await.expect("up1 json");
        assert_eq!(up1_json["data"]["folders"], json!([folder_id]));
        let tags: Vec<String> = up1_json["data"]["tags"]
            .as_array()
            .expect("tags array")
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        assert!(tags.contains(&"camera-backup".to_string()));
        assert!(tags.contains(&"phone".to_string()));

        // Stream-upload second image and move it to trash so check-hashes ignores it.
        let up2 = client
            .post(format!(
                "{}?filename=IMG_0002.png&mimeType=image%2Fpng",
                rpc_url(addr, "/api/item/upload/stream")
            ))
            .header(header::AUTHORIZATION, &auth)
            .header("x-suzaku-blake3", &trashed_hash)
            .body(trashed_bytes)
            .send()
            .await
            .expect("stream upload 2");
        assert_eq!(up2.status(), StatusCode::OK);
        let up2_json: Value = up2.json().await.expect("up2 json");
        let trashed_id = up2_json["data"]["id"].as_str().expect("trashed id");
        let trash_res = client
            .post(rpc_url(addr, "/api/item/moveToTrash"))
            .header(header::AUTHORIZATION, &auth)
            .json(&json!({ "itemIds": [trashed_id] }))
            .send()
            .await
            .expect("trash item");
        assert_eq!(trash_res.status(), StatusCode::OK);

        // 4) Batch check returns only the active non-trashed hash.
        let check_res = client
            .post(rpc_url(addr, "/api/item/check-hashes"))
            .header(header::AUTHORIZATION, &auth)
            .json(&json!({ "hashes": [active_hash, trashed_hash, missing_hash] }))
            .send()
            .await
            .expect("check-hashes");
        assert_eq!(check_res.status(), StatusCode::OK);
        let check_json: Value = check_res.json().await.expect("check json");
        assert_eq!(check_json["status"], json!("success"));
        assert_eq!(check_json["data"]["existing"], json!([active_hash]));

        // 5) Malformed hex, uppercase hex, non-string, and >256 batches return HTTP 400.
        for bad_body in [
            json!({}),
            json!({ "hashes": "not-an-array" }),
            json!({ "hashes": ["abcd"] }),
            json!({ "hashes": [active_hash.to_uppercase()] }),
            json!({ "hashes": ["z".repeat(64)] }),
            json!({ "hashes": [12345] }),
            json!({ "hashes": (0..257).map(|i| blake3::hash(format!("h{i}").as_bytes()).to_hex().to_string()).collect::<Vec<_>>() }),
        ] {
            let bad = client
                .post(rpc_url(addr, "/api/item/check-hashes"))
                .header(header::AUTHORIZATION, &auth)
                .json(&bad_body)
                .send()
                .await
                .expect("bad check-hashes");
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "body: {bad_body}");
        }

        // 6) The largest supported batch still returns only active matches.
        let mut batch: Vec<String> = (0..255)
            .map(|i| {
                blake3::hash(format!("probe-{i}").as_bytes())
                    .to_hex()
                    .to_string()
            })
            .collect();
        batch.push(active_hash.clone());
        let perf_res = client
            .post(rpc_url(addr, "/api/item/check-hashes"))
            .header(header::AUTHORIZATION, &auth)
            .json(&json!({ "hashes": batch }))
            .send()
            .await
            .expect("perf check-hashes");
        assert_eq!(perf_res.status(), StatusCode::OK);
        let perf_json: Value = perf_res.json().await.expect("perf json");
        assert_eq!(perf_json["data"]["existing"], json!([active_hash]));
        let library = check_json["data"]["backupLibraryId"].as_str().unwrap();
        assert_eq!(library.len(), 64);
        assert_eq!(library, expected_id);
        for endpoint in [
            "/api/item/check-hashes",
            "/api/item/upload/stream?filename=private.jpg",
        ] {
            let mismatch = client
                .post(rpc_url(addr, endpoint))
                .header(header::AUTHORIZATION, &auth)
                .header("x-suzaku-backup-library", "other")
                .json(&json!({"hashes": [], "backupLibraryId": "other"}))
                .send()
                .await
                .unwrap();
            assert_eq!(mismatch.status(), StatusCode::CONFLICT);
        }
    }

    #[tokio::test]
    async fn desktop_poll_tray_param_and_disconnect_update_bridge_state() {
        let state = DaemonState::open_in_memory().expect("open in-memory state");
        let token = "bridge-tray-token".to_string();
        let auth = format!("Bearer {token}");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let router = build_router_with_auth(state.clone(), Some(token));
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve router");
        });
        let client = reqwest::Client::new();

        assert!(!state.desktop_bridge.is_desktop_connected());
        assert!(!state.desktop_bridge.desktop_owns_tray());

        let poll_no_tray = client
            .get(rpc_url(addr, "/api/desktop/poll?tray=0"))
            .header(header::AUTHORIZATION, &auth)
            .send()
            .await
            .expect("poll tray=0");
        assert_eq!(poll_no_tray.status(), StatusCode::OK);
        assert!(state.desktop_bridge.is_desktop_connected());
        assert!(!state.desktop_bridge.desktop_owns_tray());

        let poll_with_tray = client
            .get(rpc_url(addr, "/api/desktop/poll?tray=1"))
            .header(header::AUTHORIZATION, &auth)
            .send()
            .await
            .expect("poll tray=1");
        assert_eq!(poll_with_tray.status(), StatusCode::OK);
        assert!(state.desktop_bridge.is_desktop_connected());
        assert!(state.desktop_bridge.desktop_owns_tray());

        // Clean disconnect immediately clears both connected and tray ownership.
        let disc = client
            .post(rpc_url(addr, "/api/desktop/disconnect"))
            .header(header::AUTHORIZATION, &auth)
            .json(&json!({}))
            .send()
            .await
            .expect("disconnect");
        assert_eq!(disc.status(), StatusCode::OK);
        assert!(!state.desktop_bridge.is_desktop_connected());
        assert!(!state.desktop_bridge.desktop_owns_tray());

        // Regression test (disconnect race): an in-flight long-poll parked on `/api/desktop/poll?tray=1`
        // must be woken and exit WITHOUT resurrecting `is_desktop_connected()` or `desktop_owns_tray()`.
        let inflight_client = client.clone();
        let inflight_auth = auth.clone();
        let inflight = tokio::spawn(async move {
            inflight_client
                .get(rpc_url(addr, "/api/desktop/poll?tray=1"))
                .header(header::AUTHORIZATION, &inflight_auth)
                .send()
                .await
                .expect("in-flight poll")
        });
        // Wait until the long-poll has registered Desktop as connected.
        for _ in 0..50 {
            if state.desktop_bridge.desktop_owns_tray() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(state.desktop_bridge.desktop_owns_tray());

        let disc2 = client
            .post(rpc_url(addr, "/api/desktop/disconnect"))
            .header(header::AUTHORIZATION, &auth)
            .json(&json!({}))
            .send()
            .await
            .expect("second disconnect");
        assert_eq!(disc2.status(), StatusCode::OK);
        let inflight_resp = inflight.await.expect("join inflight");
        assert_eq!(inflight_resp.status(), StatusCode::OK);
        assert!(
            !state.desktop_bridge.is_desktop_connected(),
            "in-flight long-poll must not resurrect disconnected Desktop"
        );
        assert!(
            !state.desktop_bridge.desktop_owns_tray(),
            "in-flight long-poll must not re-claim tray after disconnect"
        );
    }
}
