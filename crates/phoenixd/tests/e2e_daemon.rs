//! End-to-end integration suite for `phoenixd` (W4-03).
//!
//! Each test builds a realistic temp Eagle library, adopts it into a file-backed
//! [`DaemonState`], starts the real `axum` HTTP router on an ephemeral loopback port and — on
//! Unix — a local IPC socket backed by the same state, then drives the full lifecycle across
//! both transports:
//!
//! - reads (`GetStats`, `ListFolders`, `ListTags`, `ListTagGroups`, `GetItem`),
//! - queries (`OpenQuery`, `FetchWindow`, `CloseQuery`) with tag, normalized-extension and CJK
//!   FTS filters,
//! - the JSON `/rpc` and `postcard` `/rpc/bin` endpoints plus stateful `/mcp` tools,
//! - a `phoenix_propose_change_set` proposal that must not mutate anything until applied,
//! - apply/undo round-trips that keep SQLite, the in-memory `LibraryIndex` and the index epoch
//!   in lockstep,
//! - the 30-day trash purge and 90-day `op_log` prune.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, FolderId, Item, ItemId, MediaKind, Query,
    SortDir, SortKey, TagGroupId, TagId, TagPredicate,
};
use phoenix_db::items::ItemRepository;
use phoenix_db::op_log::OpLogRepository;
use phoenix_protocol::{
    McpToolCall, McpToolResult, QueryHandle, RpcEnvelope, RpcRequest, RpcResponse, WindowRequest,
    WindowResponse,
};
use phoenixd::state::DaemonState;
use serde_json::{Value, json};
use tempfile::TempDir;

/// Milliseconds in one day.
const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

// ---------------------------------------------------------------------------
// Fixture: a realistic temp Eagle library
// ---------------------------------------------------------------------------

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture directory");
    }
    std::fs::write(path, bytes).expect("write fixture file");
}

fn write_json(path: &Path, body: &str) {
    write_file(path, body.as_bytes());
}

/// Synthetic Eagle library with three nested folders, two tag groups, and three items:
/// a CJK-named image, a Latin image, and a CJK-named video with duration and thumbnails.
/// A corrupt `.info` directory checks that adoption tolerates broken rows.
fn synthetic_library() -> TempDir {
    let dir = tempfile::tempdir().expect("library tempdir");
    let root = dir.path();

    write_json(
        &root.join("metadata.json"),
        r##"{
            "folders": [
                {
                    "id": "FOLDERROOT01",
                    "name": "Library",
                    "description": "Everything",
                    "children": [
                        {
                            "id": "FOLDERSUB002",
                            "name": "Characters",
                            "children": [
                                { "id": "FOLDERDEEP003", "name": "Maid", "tags": ["cat"] }
                            ]
                        }
                    ]
                }
            ],
            "smartFolders": [],
            "tagsGroups": [
                { "id": "GROUPGENRE001", "name": "Genre", "tags": ["cat", "dog"], "color": "#FF0000" },
                { "id": "GROUPMOOD0002", "name": "Mood", "tags": ["walk"], "color": "#00FF00" }
            ],
            "modificationTime": 1234,
            "applicationVersion": "4.0.0"
        }"##,
    );

    // 白猫メイド: CJK-named image with a palette, annotation, URL and thumbnail sidecar.
    write_json(
        &root.join("images/A1.info/metadata.json"),
        r##"{
            "id": "A1",
            "name": "白猫メイド",
            "ext": "jpg",
            "size": 2048,
            "width": 800,
            "height": 600,
            "btime": 1000,
            "mtime": 2000,
            "star": 3,
            "tags": ["cat"],
            "folders": ["FOLDERROOT01"],
            "annotation": "メイド服の白猫",
            "url": "https://example.test/white-cat",
            "palettes": [{ "color": [255, 0, 0], "ratio": 0.6 }]
        }"##,
    );
    write_file(&root.join("images/A1.info/白猫メイド.jpg"), b"jpeg-bytes");
    write_file(
        &root.join("images/A1.info/白猫メイド_thumbnail.jpg"),
        b"thumbnail-jpeg",
    );

    // sunset: plain PNG nested one level below the root folder.
    write_json(
        &root.join("images/A2.info/metadata.json"),
        r##"{
            "id": "A2",
            "name": "sunset",
            "ext": "png",
            "size": 1024,
            "width": 1024,
            "height": 512,
            "btime": 500,
            "mtime": 500,
            "tags": ["dog"],
            "folders": ["FOLDERSUB002"],
            "palettes": [{ "color": [20, 184, 166], "ratio": 0.42 }]
        }"##,
    );
    write_file(&root.join("images/A2.info/sunset.png"), b"png-bytes");

    // 猫の散歩: a video with a real duration, two tags and a poster thumbnail.
    write_json(
        &root.join("images/A3.info/metadata.json"),
        r##"{
            "id": "A3",
            "name": "猫の散歩",
            "ext": "mp4",
            "size": 4096,
            "width": 1920,
            "height": 1080,
            "btime": 3000,
            "mtime": 3000,
            "tags": ["walk", "cat"],
            "folders": ["FOLDERDEEP003"],
            "duration": 12.345,
            "palettes": [{ "color": [10, 20, 30], "ratio": 0.8 }]
        }"##,
    );
    write_file(&root.join("images/A3.info/猫の散歩.mp4"), b"mp4-bytes");
    write_file(
        &root.join("images/A3.info/猫の散歩_thumbnail.jpg"),
        b"video-thumbnail",
    );

    // A corrupt item directory must be skipped, not abort adoption.
    write_file(&root.join("images/BROKEN.info/metadata.json"), b"{not json");

    dir
}

// ---------------------------------------------------------------------------
// Harness: file-backed state + HTTP server + optional Unix IPC server
// ---------------------------------------------------------------------------

/// Which transport a request travels over.
enum Transport {
    Http,
    #[cfg(unix)]
    Ipc,
}

struct Harness {
    _library: TempDir,
    _work: TempDir,
    state: DaemonState,
    client: reqwest::Client,
    base_url: String,
    next_request_id: AtomicU64,
    #[cfg(unix)]
    socket_path: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        let library = synthetic_library();
        let work = tempfile::tempdir().expect("work tempdir");
        // MCP fails closed without the user's settings file: grant Direct Control explicitly.
        let settings = work.path().join("desktop_settings.json");
        std::fs::write(
            &settings,
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl" }"#,
        )
        .expect("write desktop settings");
        let state = DaemonState::open(&work.path().join("phoenix.db"))
            .expect("open daemon state")
            .with_mcp_settings(settings);

        let progress = state
            .adopt_eagle_library(library.path())
            .expect("adopt fixture library");
        assert_eq!(progress.scanned_dirs, 4);
        assert_eq!(progress.parsed_items, 3);
        assert_eq!(progress.skipped_items, 1);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral http port");
        let addr = listener.local_addr().expect("http local addr");
        let router_state = state.clone();
        let _http = tokio::spawn(async move {
            axum::serve(listener, phoenixd::http::build_router(router_state))
                .await
                .expect("serve http router");
        });

        #[cfg(unix)]
        let socket_path = {
            let path = work.path().join("phoenix.sock");
            let ipc_state = state.clone();
            let _ipc = tokio::spawn(phoenixd::ipc::serve_ipc_with_state(
                phoenixd::ipc::IpcServerConfig::new(path.clone()),
                ipc_state,
            ));
            wait_for_ipc_socket(&path).await;
            path
        };

        Self {
            _library: library,
            _work: work,
            state,
            client: reqwest::Client::new(),
            base_url: format!("http://{addr}"),
            next_request_id: AtomicU64::new(1),
            #[cfg(unix)]
            socket_path,
        }
    }

    /// One JSON `/rpc` round-trip; request ids are correlated on both sides.
    async fn rpc(&self, payload: RpcRequest) -> RpcResponse {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let response = self
            .client
            .post(format!("{}/rpc", self.base_url))
            .json(&RpcEnvelope {
                request_id,
                payload,
            })
            .send()
            .await
            .expect("http rpc request");
        assert!(
            response.status().is_success(),
            "http rpc returned {}",
            response.status()
        );
        let decoded: RpcEnvelope<RpcResponse> =
            response.json().await.expect("decode http rpc response");
        assert_eq!(decoded.request_id, request_id, "request id was lost");
        decoded.payload
    }

    /// One `postcard` `/rpc/bin` round-trip.
    async fn rpc_binary(&self, payload: RpcRequest) -> RpcResponse {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let body = postcard::to_allocvec(&RpcEnvelope {
            request_id,
            payload,
        })
        .expect("encode postcard request");
        let response = self
            .client
            .post(format!("{}/rpc/bin", self.base_url))
            .header("content-type", "application/octet-stream")
            .body(body)
            .send()
            .await
            .expect("http binary rpc request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some("application/octet-stream")
        );
        let bytes = response.bytes().await.expect("binary rpc body");
        let decoded: RpcEnvelope<RpcResponse> =
            postcard::from_bytes(&bytes).expect("decode postcard response");
        assert_eq!(decoded.request_id, request_id, "request id was lost");
        decoded.payload
    }

    /// One stateful `/mcp` tool call.
    async fn mcp(&self, name: &str, arguments: Value) -> McpToolResult {
        let response = self
            .client
            .post(format!("{}/mcp", self.base_url))
            .json(&McpToolCall {
                name: name.to_string(),
                arguments,
            })
            .send()
            .await
            .expect("http mcp request");
        assert!(
            response.status().is_success(),
            "mcp returned {}",
            response.status()
        );
        response.json().await.expect("decode mcp response")
    }

    /// Sends the same request over the selected transport.
    async fn exchange(&self, transport: &Transport, payload: RpcRequest) -> RpcResponse {
        match transport {
            Transport::Http => self.rpc(payload).await,
            #[cfg(unix)]
            Transport::Ipc => {
                let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
                let envelope = RpcEnvelope {
                    request_id,
                    payload,
                };
                let response = phoenixd::ipc::send_ipc_request(&self.socket_path, &envelope)
                    .await
                    .expect("ipc rpc request");
                assert_eq!(response.request_id, request_id, "request id was lost");
                response.payload
            }
        }
    }

    async fn item(&self, id: ItemId) -> Item {
        match self.rpc(RpcRequest::GetItem { id }).await {
            RpcResponse::Item(item) => item,
            other => panic!("expected Item, got {other:?}"),
        }
    }

    fn current_epoch(&self) -> u64 {
        self.state.current_epoch()
    }

    fn index_epoch(&self) -> u64 {
        self.state.index.read().expect("index read lock").epoch
    }

    fn cached_queries(&self) -> usize {
        self.state.queries.read().expect("query cache lock").len()
    }
}

#[cfg(unix)]
async fn wait_for_ipc_socket(path: &Path) {
    for _ in 0..200 {
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("ipc socket was never ready: {}", path.display());
}

/// Starts the real router on an ephemeral loopback port, optionally requiring a bearer token.
async fn spawn_http_router(state: &DaemonState, bearer_token: Option<&str>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral http port");
    let addr = listener.local_addr().expect("http local addr");
    let router =
        phoenixd::http::build_router_with_auth(state.clone(), bearer_token.map(str::to_string));
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve http router");
    });
    format!("http://{addr}")
}

fn ping_envelope_bytes() -> Vec<u8> {
    postcard::to_allocvec(&RpcEnvelope {
        request_id: 91,
        payload: RpcRequest::Ping,
    })
    .expect("encode ping envelope")
}

fn expect_query_opened(response: RpcResponse) -> (QueryHandle, u64, u32) {
    match response {
        RpcResponse::QueryOpened {
            handle,
            epoch,
            total_count,
        } => (handle, epoch, total_count),
        other => panic!("expected QueryOpened, got {other:?}"),
    }
}

fn expect_window(response: RpcResponse) -> WindowResponse {
    match response {
        RpcResponse::Window(window) => window,
        other => panic!("expected Window, got {other:?}"),
    }
}

fn op_log_len(h: &Harness) -> usize {
    let db = h.state.db.lock().expect("db lock");
    db.list_op_log_since(0, 10_000).expect("read op log").len()
}

fn change_set_count(h: &Harness) -> i64 {
    h.state
        .db
        .lock()
        .expect("db lock")
        .conn()
        .query_row("SELECT COUNT(*) FROM change_sets", [], |row| row.get(0))
        .expect("count change sets")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_millis() as i64
}

/// Applies a one-op `MoveToTrash` change set stamped at `at_ms`.
async fn apply_trash(h: &Harness, id: ChangeSetId, item_id: ItemId, at_ms: i64) {
    let change_set = ChangeSet {
        id,
        summary: "move to trash".into(),
        actor: "user".into(),
        created_at_ms: at_ms,
        state: ChangeSetState::Proposed,
        ops: vec![ChangeOp::MoveToTrash { item_id }],
    };
    match h.rpc(RpcRequest::ApplyChangeSet { change_set }).await {
        RpcResponse::ChangeSetApplied { applied_ops, .. } => assert_eq!(applied_ops, 1),
        other => panic!("expected ChangeSetApplied, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Shared read/query lifecycle, exercised over either transport
// ---------------------------------------------------------------------------

async fn exercise_read_lifecycle(h: &Harness, transport: &Transport) {
    match h.exchange(transport, RpcRequest::GetStats).await {
        RpcResponse::Stats(stats) => {
            assert_eq!(stats.total_items, 3);
            assert_eq!(stats.total_folders, 3);
            assert_eq!(stats.total_tags, 3);
            assert_eq!(stats.total_bytes, 2048 + 1024 + 4096);
            assert_eq!(stats.pending_ai_jobs, 0);
            assert_eq!(stats.epoch, h.current_epoch());
        }
        other => panic!("expected Stats, got {other:?}"),
    }

    match h.exchange(transport, RpcRequest::ListFolders).await {
        RpcResponse::Folders(folders) => {
            assert_eq!(folders.len(), 3);
            let library = folders
                .iter()
                .find(|folder| folder.name == "Library")
                .expect("Library folder");
            assert_eq!(library.id, FolderId(1));
            assert_eq!(library.parent_id, None);
            assert_eq!(library.description.as_deref(), Some("Everything"));

            let characters = folders
                .iter()
                .find(|folder| folder.name == "Characters")
                .expect("Characters folder");
            assert_eq!(characters.id, FolderId(2));
            assert_eq!(characters.parent_id, Some(FolderId(1)));

            let maid = folders
                .iter()
                .find(|folder| folder.name == "Maid")
                .expect("Maid folder");
            assert_eq!(maid.id, FolderId(3));
            assert_eq!(maid.parent_id, Some(FolderId(2)));
            assert_eq!(maid.tags, vec!["cat".to_string()]);
        }
        other => panic!("expected Folders, got {other:?}"),
    }

    match h.exchange(transport, RpcRequest::ListTags).await {
        RpcResponse::Tags(tags) => {
            assert_eq!(tags.len(), 3);
            let tag = |name: &str| {
                tags.iter()
                    .find(|tag| tag.name == name)
                    .unwrap_or_else(|| panic!("tag `{name}` missing"))
            };
            assert_eq!(tag("cat").id, TagId(1));
            assert_eq!(tag("cat").group_id, Some(TagGroupId(1)));
            assert_eq!(tag("dog").id, TagId(2));
            assert_eq!(tag("dog").group_id, Some(TagGroupId(1)));
            assert_eq!(tag("walk").id, TagId(3));
            assert_eq!(tag("walk").group_id, Some(TagGroupId(2)));
        }
        other => panic!("expected Tags, got {other:?}"),
    }

    match h.exchange(transport, RpcRequest::ListTagGroups).await {
        RpcResponse::TagGroups(groups) => {
            assert_eq!(groups.len(), 2);
            assert_eq!(groups[0].name, "Genre");
            assert_eq!(groups[0].color_hex, "#ff0000");
            assert_eq!(groups[1].name, "Mood");
            assert_eq!(groups[1].color_hex, "#00ff00");
        }
        other => panic!("expected TagGroups, got {other:?}"),
    }

    match h
        .exchange(transport, RpcRequest::GetItem { id: ItemId(1) })
        .await
    {
        RpcResponse::Item(item) => {
            assert_eq!(item.name, "白猫メイド");
            assert_eq!(item.ext, "jpg");
            assert_eq!(item.kind, MediaKind::Image);
            assert_eq!(item.size_bytes, 2048);
            assert_eq!((item.width, item.height), (800, 600));
            assert_eq!(item.duration_ms, None);
            assert_eq!(item.rating, 3);
            assert_eq!(item.folders, vec![FolderId(1)]);
            assert_eq!(item.tags.len(), 1);
            assert_eq!(item.tags[0].tag_id, TagId(1));
            assert_eq!(item.tags[0].provenance.source, "eagle-import");
            assert_eq!(item.palettes.len(), 1);
            assert_eq!(item.annotation.as_deref(), Some("メイド服の白猫"));
        }
        other => panic!("expected Item, got {other:?}"),
    }

    match h
        .exchange(transport, RpcRequest::GetItem { id: ItemId(3) })
        .await
    {
        RpcResponse::Item(item) => {
            assert_eq!(item.name, "猫の散歩");
            assert_eq!(item.kind, MediaKind::Video);
            assert_eq!(item.duration_ms, Some(12_345));
            assert_eq!(item.folders, vec![FolderId(3)]);
        }
        other => panic!("expected Item, got {other:?}"),
    }

    match h
        .exchange(transport, RpcRequest::GetItem { id: ItemId(404) })
        .await
    {
        RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
        other => panic!("expected Error, got {other:?}"),
    }

    // Tag filter: `cat` matches the maid image and the video, newest first.
    let tag_query = Query {
        filter: phoenix_core::Filter {
            tags: vec![TagPredicate::Has(TagId(1))],
            ..Default::default()
        },
        sort_key: SortKey::CreatedAt,
        sort_dir: SortDir::Desc,
    };
    let (handle, epoch, total) = expect_query_opened(
        h.exchange(
            transport,
            RpcRequest::OpenQuery {
                query: tag_query.clone(),
            },
        )
        .await,
    );
    assert_eq!(total, 2);
    assert_eq!(epoch, h.current_epoch());

    let window = expect_window(
        h.exchange(
            transport,
            RpcRequest::FetchWindow(WindowRequest {
                handle,
                offset: 0,
                limit: 10,
            }),
        )
        .await,
    );
    assert_eq!(window.handle, handle);
    assert_eq!(window.total_count, 2);
    assert_eq!(window.epoch, epoch);
    assert_eq!(
        window.items.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![ItemId(3), ItemId(1)]
    );
    assert_eq!(window.items[0].name, "猫の散歩");

    // Paging past the start returns the older hit with the same total.
    let window = expect_window(
        h.exchange(
            transport,
            RpcRequest::FetchWindow(WindowRequest {
                handle,
                offset: 1,
                limit: 1,
            }),
        )
        .await,
    );
    assert_eq!(window.offset, 1);
    assert_eq!(window.total_count, 2);
    assert_eq!(window.items.len(), 1);
    assert_eq!(window.items[0].id, ItemId(1));

    match h
        .exchange(transport, RpcRequest::CloseQuery { handle })
        .await
    {
        RpcResponse::QueryClosed => {}
        other => panic!("expected QueryClosed, got {other:?}"),
    }
    match h
        .exchange(
            transport,
            RpcRequest::FetchWindow(WindowRequest {
                handle,
                offset: 0,
                limit: 10,
            }),
        )
        .await
    {
        RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
        other => panic!("expected Error after CloseQuery, got {other:?}"),
    }

    // Normalized extension filter: the stored extension is lowercase `mp4`.
    let extension_query = Query {
        filter: phoenix_core::Filter {
            extensions: vec!["MP4".into()],
            ..Default::default()
        },
        ..Default::default()
    };
    let (handle, _, total) = expect_query_opened(
        h.exchange(
            transport,
            RpcRequest::OpenQuery {
                query: extension_query,
            },
        )
        .await,
    );
    assert_eq!(total, 1);
    let window = expect_window(
        h.exchange(
            transport,
            RpcRequest::FetchWindow(WindowRequest {
                handle,
                offset: 0,
                limit: 10,
            }),
        )
        .await,
    );
    assert_eq!(window.items.len(), 1);
    assert_eq!(window.items[0].name, "猫の散歩");
    assert_eq!(window.items[0].kind, MediaKind::Video);
    assert_eq!(window.items[0].duration_ms, Some(12_345));
    assert!(
        matches!(
            h.exchange(transport, RpcRequest::CloseQuery { handle })
                .await,
            RpcResponse::QueryClosed
        ),
        "close extension query"
    );

    // Japanese CJK FTS5 text query over the shared SQLite index.
    let text_query = Query {
        filter: phoenix_core::Filter {
            text_query: Some("白猫メ".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let (handle, _, total) = expect_query_opened(
        h.exchange(transport, RpcRequest::OpenQuery { query: text_query })
            .await,
    );
    assert_eq!(total, 1);
    let window = expect_window(
        h.exchange(
            transport,
            RpcRequest::FetchWindow(WindowRequest {
                handle,
                offset: 0,
                limit: 10,
            }),
        )
        .await,
    );
    assert_eq!(window.items.len(), 1);
    assert_eq!(window.items[0].id, ItemId(1));
    assert_eq!(window.items[0].name, "白猫メイド");
    assert!(
        matches!(
            h.exchange(transport, RpcRequest::CloseQuery { handle })
                .await,
            RpcResponse::QueryClosed
        ),
        "close text query"
    );

    // Recursive folder filter: the root folder contains every item.
    let recursive_query = Query {
        filter: phoenix_core::Filter {
            folder_id: Some(FolderId(1)),
            include_subfolders: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let (handle, _, total) = expect_query_opened(
        h.exchange(
            transport,
            RpcRequest::OpenQuery {
                query: recursive_query,
            },
        )
        .await,
    );
    assert_eq!(total, 3);
    assert!(
        matches!(
            h.exchange(transport, RpcRequest::CloseQuery { handle })
                .await,
            RpcResponse::QueryClosed
        ),
        "close recursive query"
    );

    // Every open handle was closed, so the bounded cache holds nothing for this transport.
    assert_eq!(h.cached_queries(), 0);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_transport_serves_reads_binary_rpc_and_stateful_mcp_tools() {
    let h = Harness::start().await;

    let health: Value = h
        .client
        .get(format!("{}/health", h.base_url))
        .send()
        .await
        .expect("health request")
        .json()
        .await
        .expect("health json");
    assert_eq!(health["ok"], json!(true));
    assert_eq!(health["service"], json!("suzakud"));
    assert_eq!(health["version"], json!(env!("CARGO_PKG_VERSION")));
    assert_eq!(health["epoch"].as_u64(), Some(h.current_epoch()));

    exercise_read_lifecycle(&h, &Transport::Http).await;

    // `/rpc/bin` carries the same envelopes as raw postcard bytes.
    match h.rpc_binary(RpcRequest::GetStats).await {
        RpcResponse::Stats(stats) => {
            assert_eq!(stats.total_items, 3);
            assert_eq!(stats.total_folders, 3);
            assert_eq!(stats.total_tags, 3);
            assert_eq!(stats.epoch, h.current_epoch());
        }
        other => panic!("expected Stats over postcard, got {other:?}"),
    }
    match h.rpc_binary(RpcRequest::ListTagGroups).await {
        RpcResponse::TagGroups(groups) => {
            assert_eq!(groups.len(), 2);
            assert_eq!(groups[0].name, "Genre");
        }
        other => panic!("expected TagGroups over postcard, got {other:?}"),
    }

    // Stateful MCP tools run against the same daemon state.
    let stats = h.mcp("phoenix_stats", json!({})).await;
    assert!(stats.ok, "phoenix_stats failed: {:?}", stats.payload);
    assert_eq!(stats.payload["stats"]["total_items"], json!(3));
    assert_eq!(stats.payload["stats"]["total_folders"], json!(3));
    assert_eq!(stats.payload["stats"]["total_tags"], json!(3));
    assert_eq!(stats.payload["stats"]["total_bytes"], json!(7168));
    assert_eq!(
        stats.payload["stats"]["epoch"].as_u64(),
        Some(h.current_epoch())
    );

    let search = h
        .mcp("phoenix_search", json!({ "query": "白猫メ", "limit": 5 }))
        .await;
    assert!(search.ok, "phoenix_search failed: {:?}", search.payload);
    assert_eq!(search.payload["total_count"], json!(1));
    assert_eq!(search.payload["items"][0]["id"], json!(1));
    assert_eq!(search.payload["items"][0]["name"], json!("白猫メイド"));

    // Structured filters combine with the same normalized extension logic as `/rpc`.
    let filtered = h
        .mcp(
            "phoenix_search",
            json!({ "tags": [1], "extensions": ["MP4"], "limit": 10 }),
        )
        .await;
    assert!(
        filtered.ok,
        "filtered search failed: {:?}",
        filtered.payload
    );
    assert_eq!(filtered.payload["total_count"], json!(1));
    assert_eq!(filtered.payload["items"][0]["id"], json!(3));
    assert_eq!(filtered.payload["items"][0]["name"], json!("猫の散歩"));
    assert_eq!(filtered.payload["items"][0]["kind"], json!("Video"));
    assert_eq!(filtered.payload["items"][0]["duration_ms"], json!(12_345));
}

#[cfg(unix)]
#[tokio::test]
async fn unix_ipc_transport_matches_the_http_read_lifecycle() {
    let h = Harness::start().await;
    exercise_read_lifecycle(&h, &Transport::Ipc).await;
}

#[tokio::test]
async fn change_set_lifecycle_apply_undo_trash_purge_and_op_log_prune() {
    let h = Harness::start().await;

    let epoch_before = h.current_epoch();
    let item_before = h.item(ItemId(1)).await;
    let op_log_before = op_log_len(&h);
    let change_sets_before = change_set_count(&h);
    assert_eq!(item_before.rating, 3);
    assert_eq!(item_before.name, "白猫メイド");
    assert!(!item_before.favourite);

    // 1. An MCP proposal is inert data: it must not touch SQLite, the index or the op log.
    let proposal = h
        .mcp(
            "phoenix_propose_change_set",
            json!({
                "summary": "curate the maid highlight",
                "actor": "assistant",
                "change_set_id": 501,
                "created_at_ms": 1_000,
                "ops": [
                    { "SetRating": { "item_id": 1, "rating": 5 } },
                    { "SetFavourite": { "item_id": 1, "favourite": true } },
                    { "RenameItem": { "item_id": 1, "name": "白猫メイド改" } },
                    { "AddToFolder": { "item_id": 1, "folder_id": 2 } }
                ]
            }),
        )
        .await;
    assert!(
        proposal.ok,
        "phoenix_propose_change_set failed: {:?}",
        proposal.payload
    );
    assert_eq!(proposal.payload["applied"], json!(false));
    assert_eq!(proposal.payload["state"], json!("Proposed"));
    assert_eq!(proposal.payload["change_set"]["state"], json!("Proposed"));
    assert_eq!(proposal.payload["summary"]["total_ops"], json!(4));
    assert_eq!(proposal.payload["summary"]["affected_items"], json!(1));
    assert_eq!(
        proposal.payload["summary"]["has_destructive_ops"],
        json!(false)
    );

    assert_eq!(h.current_epoch(), epoch_before, "proposal bumped the epoch");
    assert_eq!(h.index_epoch(), epoch_before);
    assert_eq!(h.item(ItemId(1)).await, item_before);
    assert_eq!(op_log_len(&h), op_log_before, "proposal wrote the op log");
    assert_eq!(
        change_set_count(&h),
        change_sets_before,
        "proposal persisted a change set"
    );

    let change_set: ChangeSet =
        serde_json::from_value(proposal.payload["change_set"].clone()).expect("decode proposal");
    assert_eq!(change_set.id, ChangeSetId(501));
    assert_eq!(change_set.state, ChangeSetState::Proposed);
    assert_eq!(change_set.ops.len(), 4);

    // 2. Applying the proposal persists it and advances DB + index + epoch together.
    let applied_epoch = match h.rpc(RpcRequest::ApplyChangeSet { change_set }).await {
        RpcResponse::ChangeSetApplied {
            id,
            epoch,
            applied_ops,
        } => {
            assert_eq!(id, ChangeSetId(501));
            assert_eq!(applied_ops, 4);
            epoch
        }
        other => panic!("expected ChangeSetApplied, got {other:?}"),
    };
    assert!(applied_epoch > epoch_before);
    assert_eq!(h.current_epoch(), applied_epoch);
    assert_eq!(h.index_epoch(), applied_epoch);

    let applied_item = h.item(ItemId(1)).await;
    assert_eq!(applied_item.rating, 5);
    assert!(applied_item.favourite);
    assert_eq!(applied_item.name, "白猫メイド改");
    assert_eq!(applied_item.folders, vec![FolderId(1), FolderId(2)]);
    {
        let index = h.state.index.read().expect("index read lock");
        assert_eq!(index.epoch, applied_epoch);
        assert_eq!(index.columns.rating[1], 5);
        assert_eq!(index.columns.name_lower[1], "白猫メイド改");
        assert!(index.bitmaps.favourites.contains(1));
        assert!(
            index
                .bitmaps
                .by_folder_direct
                .get(&FolderId(2))
                .is_some_and(|members| members.contains(1))
        );
    }

    // 3. Undo (over IPC where available) restores the exact pre-apply row and index.
    let undone_epoch = {
        #[cfg(unix)]
        let response = phoenixd::ipc::send_ipc_request(
            &h.socket_path,
            &RpcEnvelope {
                request_id: 7_777,
                payload: RpcRequest::UndoChangeSet {
                    id: ChangeSetId(501),
                },
            },
        )
        .await
        .expect("undo over unix ipc");
        #[cfg(not(unix))]
        let response = RpcEnvelope {
            request_id: 7_777,
            payload: h
                .rpc(RpcRequest::UndoChangeSet {
                    id: ChangeSetId(501),
                })
                .await,
        };
        assert_eq!(response.request_id, 7_777);
        match response.payload {
            RpcResponse::ChangeSetUndone {
                id,
                epoch,
                undone_ops,
            } => {
                assert_eq!(id, ChangeSetId(501));
                assert_eq!(undone_ops, 4);
                epoch
            }
            other => panic!("expected ChangeSetUndone, got {other:?}"),
        }
    };
    assert!(undone_epoch > applied_epoch);
    assert_eq!(h.current_epoch(), undone_epoch);
    assert_eq!(h.index_epoch(), undone_epoch);
    // Apply and undo stamp `modified_at_ms` so `/api/sync/delta` reports the change to phones;
    // everything else must be restored exactly.
    let mut item_after = h.item(ItemId(1)).await;
    assert!(
        item_after.modified_at_ms > item_before.modified_at_ms,
        "undo must stamp the item as modified for sync"
    );
    item_after.modified_at_ms = item_before.modified_at_ms;
    assert_eq!(
        item_after, item_before,
        "undo must restore the exact original item"
    );
    {
        let index = h.state.index.read().expect("index read lock");
        assert_eq!(index.epoch, undone_epoch);
        assert_eq!(index.columns.rating[1], 3);
        assert_eq!(index.columns.name_lower[1], "白猫メイド");
        assert!(!index.bitmaps.favourites.contains(1));
        assert!(
            index
                .bitmaps
                .by_folder_direct
                .get(&FolderId(2))
                .is_none_or(|members| !members.contains(1))
        );
        assert!(
            index
                .bitmaps
                .by_folder_direct
                .get(&FolderId(1))
                .is_some_and(|members| members.contains(1))
        );
    }

    // 4. 30-day trash purge: an item trashed 31 days ago expires, one trashed 10 days ago stays.
    let now = now_ms();
    let expired_trash_at = now - 31 * DAY_MS;
    let recent_trash_at = now - 10 * DAY_MS;
    apply_trash(&h, ChangeSetId(502), ItemId(2), expired_trash_at).await;
    apply_trash(&h, ChangeSetId(503), ItemId(3), recent_trash_at).await;

    match h.rpc(RpcRequest::GetItem { id: ItemId(2) }).await {
        RpcResponse::Item(item) => assert_eq!(item.trashed_at_ms, Some(expired_trash_at)),
        other => panic!("expected trashed Item, got {other:?}"),
    }
    assert_eq!(op_log_len(&h), op_log_before + 4 + 2);

    let purged = {
        let mut db = h.state.db.lock().expect("db lock");
        db.purge_expired_trash(now - 30 * DAY_MS)
            .expect("purge expired trash")
    };
    assert_eq!(purged, 1, "only the 31-day-old trash entry expires");
    assert_eq!(
        h.state.hydrate_index().expect("hydrate after purge"),
        2,
        "one live item plus the recently trashed one remain"
    );

    match h.rpc(RpcRequest::GetItem { id: ItemId(2) }).await {
        RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
        other => panic!("expected purged item to be gone, got {other:?}"),
    }
    let recent = h.item(ItemId(3)).await;
    assert_eq!(recent.trashed_at_ms, Some(recent_trash_at));

    match h.rpc(RpcRequest::GetStats).await {
        RpcResponse::Stats(stats) => {
            assert_eq!(stats.total_items, 1);
            assert_eq!(stats.total_bytes, 2048);
            assert_eq!(stats.epoch, h.current_epoch());
        }
        other => panic!("expected Stats, got {other:?}"),
    }
    {
        let index = h.state.index.read().expect("index read lock");
        assert_eq!(index.epoch, h.current_epoch());
        assert!(index.bitmaps.all_active.contains(1));
        assert!(!index.bitmaps.all_active.contains(2));
        assert!(!index.bitmaps.all_active.contains(3));
        assert!(index.bitmaps.trashed.contains(3));
        assert!(!index.bitmaps.trashed.contains(2));
    }

    // 5. 90-day op_log prune: the old proposal entries go, the recent trash entries stay.
    let prune_cutoff = now - 90 * DAY_MS;
    let pruned = {
        let mut db = h.state.db.lock().expect("db lock");
        db.prune_op_log_before(prune_cutoff).expect("prune op log")
    };
    assert_eq!(
        pruned, 4,
        "four old proposal entries are older than 90 days"
    );

    let db = h.state.db.lock().expect("db lock");
    let remaining = db.list_op_log_since(0, 100).expect("read op log");
    assert_eq!(remaining.len(), 2);
    assert!(
        remaining
            .iter()
            .all(|entry| entry.timestamp_ms > prune_cutoff)
    );
    assert_eq!(
        remaining
            .iter()
            .map(|entry| entry.change_set_id)
            .collect::<Vec<_>>(),
        vec![ChangeSetId(502), ChangeSetId(503)]
    );
    drop(db);
    assert_eq!(
        change_set_count(&h),
        2,
        "the orphaned undone change set is pruned"
    );
}

#[tokio::test]
async fn http_rejects_non_loopback_host_and_origin_headers() {
    let h = Harness::start().await;
    let client = reqwest::Client::new();
    let port = h
        .base_url
        .rsplit_once(':')
        .map(|(_, port)| port)
        .expect("base url port");

    // A rebound DNS name in `Host` is refused before any handler runs.
    let response = client
        .get(format!("{}/health", h.base_url))
        .header(reqwest::header::HOST, "evil.example")
        .send()
        .await
        .expect("rebound host request");
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);

    // The loopback `Host` carrying the real port is still accepted.
    let response = client
        .get(format!("{}/health", h.base_url))
        .header(reqwest::header::HOST, format!("127.0.0.1:{port}"))
        .send()
        .await
        .expect("loopback host request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    // A browser request originating on another site cannot reach the daemon.
    let response = client
        .get(format!("{}/health", h.base_url))
        .header(reqwest::header::ORIGIN, "http://evil.example")
        .send()
        .await
        .expect("cross-origin request");
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);

    // A loopback origin is allowed (the desktop shell's local dev server).
    let response = client
        .get(format!("{}/health", h.base_url))
        .header(reqwest::header::ORIGIN, "http://localhost:5173")
        .send()
        .await
        .expect("loopback origin request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn http_rejects_non_postcard_content_types_on_binary_rpc() {
    let h = Harness::start().await;
    let client = reqwest::Client::new();
    let url = format!("{}/rpc/bin", h.base_url);
    let body = ping_envelope_bytes();

    for content_type in [
        "text/plain",
        "application/x-www-form-urlencoded",
        "multipart/form-data; boundary=phoenix",
        "application/json",
    ] {
        let response = client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body.clone())
            .send()
            .await
            .expect("binary rpc request");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type: {content_type} must be rejected"
        );
    }

    // A CORS-simple request without `Content-Type` is refused as well.
    let response = client
        .post(&url)
        .body(body.clone())
        .send()
        .await
        .expect("missing content-type request");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    // The documented postcard content types reach the decoder and succeed.
    for content_type in ["application/octet-stream", "application/x-postcard"] {
        let response = client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body.clone())
            .send()
            .await
            .expect("postcard rpc request");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "Content-Type: {content_type} must be accepted"
        );
    }
}

#[tokio::test]
async fn http_requires_the_configured_bearer_token() {
    let state = DaemonState::open_in_memory().expect("open in-memory state");
    let base_url = spawn_http_router(&state, Some("s3cret")).await;
    let client = reqwest::Client::new();
    let rpc_url = format!("{base_url}/rpc");
    let envelope = RpcEnvelope {
        request_id: 5,
        payload: RpcRequest::Ping,
    };

    let missing = client
        .post(&rpc_url)
        .json(&envelope)
        .send()
        .await
        .expect("unauthenticated rpc");
    assert_eq!(missing.status(), reqwest::StatusCode::UNAUTHORIZED);

    let wrong = client
        .post(&rpc_url)
        .bearer_auth("s3creT")
        .json(&envelope)
        .send()
        .await
        .expect("wrong-token rpc");
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);

    let accepted = client
        .post(&rpc_url)
        .bearer_auth("s3cret")
        .json(&envelope)
        .send()
        .await
        .expect("authenticated rpc");
    assert_eq!(accepted.status(), reqwest::StatusCode::OK);
    let decoded: RpcEnvelope<RpcResponse> = accepted.json().await.expect("decode rpc response");
    assert_eq!(decoded.request_id, 5);
    assert!(matches!(decoded.payload, RpcResponse::Pong { .. }));

    // `/rpc/bin` is protected and returns 401 before looking at the body.
    let binary = client
        .post(format!("{base_url}/rpc/bin"))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(ping_envelope_bytes())
        .send()
        .await
        .expect("unauthenticated binary rpc");
    assert_eq!(binary.status(), reqwest::StatusCode::UNAUTHORIZED);

    // `/mcp` is protected too.
    let mcp = client
        .post(format!("{base_url}/mcp"))
        .json(&McpToolCall {
            name: "phoenix_stats".into(),
            arguments: json!({}),
        })
        .send()
        .await
        .expect("unauthenticated mcp call");
    assert_eq!(mcp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // A valid token unlocks the same call.
    let mcp = client
        .post(format!("{base_url}/mcp"))
        .bearer_auth("s3cret")
        .json(&McpToolCall {
            name: "phoenix_stats".into(),
            arguments: json!({}),
        })
        .send()
        .await
        .expect("authenticated mcp call");
    assert_eq!(mcp.status(), reqwest::StatusCode::OK);

    // `/health` stays reachable without a token for liveness probes.
    let health = client
        .get(format!("{base_url}/health"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn http_authenticated_non_loopback_host_policy() {
    let state = DaemonState::open_in_memory().expect("open in-memory state");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let router = phoenixd::http::build_router_with_policy(state, Some("lan-token".into()), true);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let rpc_url = format!("http://{addr}/rpc");
    let envelope = RpcEnvelope {
        request_id: 9,
        payload: RpcRequest::Ping,
    };

    let library_url = format!("http://{addr}/api/library/info");

    // An authenticated LAN Host reaches the library API when the policy opts in alongside
    // bearer auth.
    let ok = client
        .get(&library_url)
        .header(reqwest::header::HOST, "192.168.1.5:47120")
        .bearer_auth("lan-token")
        .send()
        .await
        .expect("authenticated non-loopback host request");
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    // Without the token, the same Host is still rejected with 401.
    let unauth = client
        .get(&library_url)
        .header(reqwest::header::HOST, "192.168.1.5:47120")
        .send()
        .await
        .expect("unauthenticated non-loopback host request");
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // RPC stays a local-desktop route: a LAN Host is refused even with the primary token.
    let rpc_lan_host = client
        .post(&rpc_url)
        .header(reqwest::header::HOST, "192.168.1.5:47120")
        .bearer_auth("lan-token")
        .json(&envelope)
        .send()
        .await
        .expect("rpc with non-loopback host");
    assert_eq!(rpc_lan_host.status(), reqwest::StatusCode::FORBIDDEN);

    // Cross-origin browser requests remain rejected even when non-loopback Host is enabled.
    let cross_origin = client
        .get(&library_url)
        .header(reqwest::header::HOST, "192.168.1.5:47120")
        .header(reqwest::header::ORIGIN, "https://evil.example")
        .bearer_auth("lan-token")
        .send()
        .await
        .expect("cross-origin request");
    assert_eq!(cross_origin.status(), reqwest::StatusCode::FORBIDDEN);

    server.abort();

    // Passing `allow_non_loopback_host = true` WITHOUT a token must NEVER disable the Host guard.
    let state_no_auth = DaemonState::open_in_memory().expect("open in-memory state");
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr2 = listener2.local_addr().expect("addr");
    let router2 = phoenixd::http::build_router_with_policy(state_no_auth, None, true);
    let server2 = tokio::spawn(async move {
        let _ = axum::serve(listener2, router2).await;
    });

    let blocked = client
        .get(format!("http://{addr2}/health"))
        .header(reqwest::header::HOST, "192.168.1.5:47120")
        .send()
        .await
        .expect("tokenless non-loopback host request");
    assert_eq!(blocked.status(), reqwest::StatusCode::FORBIDDEN);

    server2.abort();
}
