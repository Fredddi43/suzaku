//! Integration tests for the `/api/*` surface (`api`, `original`, `assistant`, pairing and the
//! LAN-mode guard), driven over real HTTP against an in-process router.

use std::fs;
use std::net::SocketAddr;
use std::path::Path as FsPath;

use axum::http::{StatusCode, header};
use base64::Engine as _;
use phoenix_core::{
    ContentRating, EagleId, Folder, FolderId, Item, ItemId, MediaKind, Provenance, TagAssignment,
    TagId,
};
use phoenix_db::folders::FolderRepository;
use phoenix_db::items::ItemRepository;
use phoenix_db::tags::TagRepository;
use serde_json::{Value, json};

use crate::api::{API_VERSION, BUILD_VERSION, LIBRARY_ROOT_META_KEY};
use crate::http::{RouterOptions, build_router, build_router_with_options};
use crate::server::ServerControl;
use crate::state::DaemonState;

async fn spawn_daemon() -> SocketAddr {
    spawn_daemon_with(DaemonState::open_in_memory().expect("open in-memory state")).await
}

async fn spawn_daemon_with(state: DaemonState) -> SocketAddr {
    spawn_router(build_router(state)).await
}

async fn spawn_router(router: axum::Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve router");
    });
    addr
}

fn rpc_url(addr: SocketAddr, path: &str) -> String {
    format!("http://{addr}{path}")
}

async fn get_json(addr: SocketAddr, path: &str) -> (StatusCode, Value) {
    let response = reqwest::get(rpc_url(addr, path))
        .await
        .expect("api request");
    let status = response.status();
    let body = response.json().await.expect("api json");
    (status, body)
}

/// Polls `GET /api/changeset/status` until the batch reaches `status` (30 s at most), then waits
/// for its worker to exit. The worker records the final status before it cleans up and lets go
/// of the batch claim: until then the next edit or undo is refused with 409 ("still running").
async fn wait_for_batch(addr: SocketAddr, state: &DaemonState, key: &Value, status: &str) -> Value {
    let key = key.as_str().expect("change set id");
    for _ in 0..600 {
        let (code, body) =
            get_json(addr, &format!("/api/changeset/status?changeSetId={key}")).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        if body["data"]["status"] == status {
            for _ in 0..600 {
                if !state
                    .batch_active
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    return body["data"].clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("the worker of {key} never exited");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{key} never reached {status}");
}

async fn post_json(addr: SocketAddr, path: &str, body: Value) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .post(rpc_url(addr, path))
        .json(&body)
        .send()
        .await
        .expect("api post");
    let status = response.status();
    let body = response.json().await.expect("api json");
    (status, body)
}

fn sql(state: &DaemonState, statement: &str) {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .execute_batch(statement)
        .expect("exec sql");
}

fn ids_of(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item["id"].as_str().expect("id").to_string())
        .collect()
}

fn seed_folder(
    state: &DaemonState,
    id: u32,
    eagle_id: Option<&str>,
    name: &str,
    parent: Option<FolderId>,
) {
    let mut db = state.db.lock().expect("lock db");
    let folder = Folder {
        id: FolderId(id),
        eagle_id: eagle_id.map(|eagle_id| EagleId(eagle_id.to_string())),
        parent_id: parent,
        name: name.to_string(),
        description: None,
        tags: Vec::new(),
        modified_at_ms: 5_000,
        sort_order: 0,
        cover_item_id: None,
        pinned: false,
        unseen_count: 0,
        item_count: 0,
        eagle_extra_json: None,
    };
    db.upsert_folders_batch(&[folder]).expect("upsert folder");
}

fn seed_item(
    state: &DaemonState,
    id: u32,
    eagle_id: &str,
    name: &str,
    ext: &str,
    tags: &[&str],
    folders: &[FolderId],
) {
    let mut db = state.db.lock().expect("lock db");
    let mut assignments = Vec::new();
    for tag_name in tags {
        let tag_id = db
            .upsert_tag(&phoenix_core::Tag {
                id: TagId(0),
                name: (*tag_name).to_string(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert tag");
        assignments.push(TagAssignment {
            tag_id,
            suggested: false,
            provenance: Provenance {
                source: "test".to_string(),
                updated_at_ms: 1,
                confidence_bps: None,
            },
        });
    }
    let item = Item {
        id: ItemId(id),
        eagle_id: EagleId(eagle_id.to_string()),
        name: name.to_string(),
        ext: ext.to_string(),
        kind: MediaKind::Image,
        size_bytes: 1234,
        width: 100,
        height: 80,
        duration_ms: None,
        created_at_ms: 1_000,
        modified_at_ms: 2_000,
        rating: 0,
        content_rating: ContentRating::Unrated,
        favourite: false,
        seen: false,
        trashed_at_ms: None,
        url: None,
        annotation: None,
        blake3_hash: None,
        phash: None,
        thumbhash: None,
        folders: folders.to_vec(),
        tags: assignments,
        palettes: Vec::new(),
        eagle_extra_json: None,
    };
    db.upsert_items_batch(&[item]).expect("upsert item");
}

fn set_library_root(state: &DaemonState, root: &FsPath) {
    let root = root.to_string_lossy().to_string();
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .execute(
            "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [LIBRARY_ROOT_META_KEY, root.as_str()],
        )
        .expect("set library root");
}

fn pattern_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x * 7 % 256) as u8, (y * 11 % 256) as u8, 120])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("encode png");
    out.into_inner()
}

#[tokio::test]
async fn application_info_reports_suzaku_identity() {
    let addr = spawn_daemon().await;
    let (status, body) = get_json(addr, "/api/application/info").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], json!("success"));
    assert_eq!(body["data"]["version"], json!(API_VERSION));
    assert_eq!(body["data"]["buildVersion"], json!(BUILD_VERSION));
    assert_eq!(body["data"]["platform"], json!(std::env::consts::OS));
    assert_eq!(body["data"]["app"], json!("Suzaku"));
}

#[tokio::test]
async fn eagle_library_info_reports_root_folders_groups_and_total() {
    let state = DaemonState::open_in_memory().expect("open state");
    let library = tempfile::tempdir().expect("library dir");
    set_library_root(&state, library.path());
    seed_folder(&state, 1, Some("FOLDERAAAA"), "Root", None);
    seed_item(&state, 1, "EAGLE0000001", "one", "jpg", &[], &[FolderId(1)]);
    let addr = spawn_daemon_with(state).await;

    let (status, body) = get_json(addr, "/api/library/info").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], json!("success"));
    assert_eq!(
        body["data"]["path"],
        json!(library.path().to_string_lossy().to_string())
    );
    assert_eq!(body["data"]["totalItems"], json!(1));
    assert_eq!(body["data"]["folders"][0]["id"], json!("FOLDERAAAA"));
    assert!(body["data"]["tagGroups"].is_array());
    assert!(body["data"]["tagsGroups"].is_array());
}

#[tokio::test]
async fn eagle_folder_list_reports_eagle_shape_and_counts() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("FOLDERAAAA"), "Root", None);
    seed_folder(&state, 2, Some("FOLDERBBBB"), "Sub", Some(FolderId(1)));
    seed_item(&state, 1, "EAGLE0000001", "one", "jpg", &[], &[FolderId(1)]);
    let addr = spawn_daemon_with(state).await;

    let (status, body) = get_json(addr, "/api/folder/list").await;
    assert_eq!(status, StatusCode::OK);
    let folders = body["data"].as_array().expect("folder array");
    assert_eq!(folders.len(), 2);

    let root = folders
        .iter()
        .find(|folder| folder["id"] == json!("FOLDERAAAA"))
        .expect("root folder");
    assert_eq!(root["name"], json!("Root"));
    assert_eq!(root["parent"], json!(null));
    assert_eq!(root["imageCount"], json!(1));
    assert_eq!(root["modificationTime"], json!(5_000));

    let sub = folders
        .iter()
        .find(|folder| folder["id"] == json!("FOLDERBBBB"))
        .expect("sub folder");
    assert_eq!(sub["parent"], json!("FOLDERAAAA"));
    assert_eq!(sub["imageCount"], json!(0));
}

#[tokio::test]
async fn eagle_item_list_filters_and_paginates() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("FOLDERAAAA"), "Root", None);
    seed_item(
        &state,
        1,
        "EAGLE0000001",
        "sunset",
        "jpg",
        &["red"],
        &[FolderId(1)],
    );
    seed_item(&state, 2, "EAGLE0000002", "forest", "png", &["green"], &[]);
    let addr = spawn_daemon_with(state).await;

    let (_, body) = get_json(addr, "/api/item/list").await;
    assert_eq!(body["data"].as_array().expect("all items").len(), 2);

    let (_, body) = get_json(addr, "/api/item/list?limit=1&offset=1").await;
    let page = body["data"].as_array().expect("paged items");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0]["id"], json!("EAGLE0000001"));

    let (_, body) = get_json(addr, "/api/item/list?ext=.JPG").await;
    let filtered = body["data"].as_array().expect("ext items");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0]["id"], json!("EAGLE0000001"));

    let (_, body) = get_json(addr, "/api/item/list?keyword=forest").await;
    let filtered = body["data"].as_array().expect("keyword items");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0]["id"], json!("EAGLE0000002"));

    let (_, body) = get_json(addr, "/api/item/list?tags=red").await;
    let filtered = body["data"].as_array().expect("tag items");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0]["id"], json!("EAGLE0000001"));

    let (_, body) = get_json(addr, "/api/item/list?folders=FOLDERAAAA").await;
    let filtered = body["data"].as_array().expect("folder items");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0]["id"], json!("EAGLE0000001"));

    let (_, body) = get_json(addr, "/api/item/list?folders=does-not-exist").await;
    assert_eq!(body["data"].as_array().expect("unknown folder").len(), 0);
}

#[tokio::test]
async fn eagle_item_info_resolves_numeric_and_eagle_ids() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("FOLDERAAAA"), "Root", None);
    seed_item(
        &state,
        1,
        "EAGLE0000001",
        "sunset",
        "jpg",
        &["red"],
        &[FolderId(1)],
    );
    let addr = spawn_daemon_with(state).await;

    let (status, by_eagle) = get_json(addr, "/api/item/info?id=EAGLE0000001").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_eagle["data"]["id"], json!("EAGLE0000001"));
    assert_eq!(by_eagle["data"]["tags"], json!(["red"]));
    assert_eq!(by_eagle["data"]["folders"], json!(["FOLDERAAAA"]));
    assert_eq!(by_eagle["data"]["star"], json!(0));

    let (status, by_numeric) = get_json(addr, "/api/item/info?id=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_numeric["data"]["id"], json!("EAGLE0000001"));

    let (status, missing) = get_json(addr, "/api/item/info?id=999").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["status"], json!("error"));
}

#[tokio::test]
async fn eagle_item_update_replaces_tags_and_fields() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_item(&state, 1, "EAGLE0000001", "before", "jpg", &["old"], &[]);
    let addr = spawn_daemon_with(state).await;

    let response = reqwest::Client::new()
        .post(rpc_url(addr, "/api/item/update"))
        .json(&json!({
            "id": "EAGLE0000001",
            "tags": ["new", "extra"],
            "annotation": "note",
            "url": "https://example.test/item",
            "star": 4,
        }))
        .send()
        .await
        .expect("update request");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("update json");
    assert_eq!(body["status"], json!("success"));
    assert_eq!(body["data"]["updated"], json!(true));

    let (status, item) = get_json(addr, "/api/item/info?id=1").await;
    assert_eq!(status, StatusCode::OK);
    let data = &item["data"];
    assert_eq!(data["annotation"], json!("note"));
    assert_eq!(data["url"], json!("https://example.test/item"));
    assert_eq!(data["star"], json!(4));
    let tags: Vec<&str> = data["tags"]
        .as_array()
        .expect("tags array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(tags.contains(&"new"));
    assert!(tags.contains(&"extra"));
    assert!(!tags.contains(&"old"));
}

#[tokio::test]
async fn list_deltas_are_idempotent_and_never_mix_with_absolute_lists() {
    let state = tree_state();
    let addr = spawn_daemon_with(state.clone()).await;
    let update = |body: Value| async move { post_json(addr, "/api/item/update", body).await };
    let tags = |id: &'static str| async move {
        let (_, item) = get_json(addr, &format!("/api/item/info?id={id}")).await;
        let mut tags: Vec<String> = item["data"]["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.as_str().map(str::to_owned))
            .collect();
        tags.sort();
        let mut folders: Vec<String> = item["data"]["folders"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.as_str().map(str::to_owned))
            .collect();
        folders.sort();
        (tags, folders, item["data"]["modificationTime"].clone())
    };
    // ITEMGRAND starts with cat and dog in the Grand folder.
    let (code, body) =
        update(json!({"id":"ITEMGRAND","addTags":["fox","cat"],"removeTags":["dog","ghost"]}))
            .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], true);
    // Names match without regard to case (as in a search).
    let (_, folded) = update(json!({"id":"ITEMGRAND","addTags":["Temp"]})).await;
    assert_eq!(folded["data"]["updated"], true);
    let (_, folded) = update(json!({"id":"ITEMGRAND","removeTags":["tEMP"]})).await;
    assert_eq!(folded["data"]["updated"], true, "{folded}");
    let (after, folders, stamp) = tags("ITEMGRAND").await;
    assert_eq!(after, ["cat", "fox"]);
    assert_eq!(folders, ["GRAND"]);
    // The same request again is a no-op: nothing is written and the item is not touched.
    let (_, again) =
        update(json!({"id":"ITEMGRAND","addTags":["fox","cat"],"removeTags":["dog","ghost"]}))
            .await;
    assert_eq!(again["data"]["updated"], false, "{again}");
    assert_eq!(
        tags("ITEMGRAND").await,
        (after.clone(), folders.clone(), stamp)
    );
    // Folders by external id, by unique name, and by numeric id; removing an unknown one is fine.
    let (code, body) = update(
        json!({"id":"ITEMGRAND","addFolders":["OTHER","Root"],"removeFolders":["GRAND","nowhere"]}),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(tags("ITEMGRAND").await.1, ["OTHER", "ROOT"]);
    let (code, _) = update(json!({"id":"ITEMGRAND","addFolders":["nowhere"]})).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    // A delta together with the absolute list it contradicts is refused, and nothing changes.
    for body in [
        json!({"id":"ITEMGRAND","tags":["x"],"addTags":["y"]}),
        json!({"id":"ITEMGRAND","tags":["x"],"removeTags":["y"]}),
        json!({"id":"ITEMGRAND","folders":["ROOT"],"addFolders":["OTHER"]}),
        json!({"id":"ITEMGRAND","addTags":"fox"}),
    ] {
        assert_eq!(update(body).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(tags("ITEMGRAND").await.0, ["cat", "fox"]);
    // A delta sent with another field is one write that carries both.
    let (_, both) = update(json!({"id":"ITEMGRAND","addTags":["owl"],"star":3})).await;
    assert_eq!(both["data"]["updated"], true);
    assert_eq!(tags("ITEMGRAND").await.0, ["cat", "fox", "owl"]);
}

#[tokio::test]
async fn eagle_item_thumbnail_serves_library_file() {
    let state = DaemonState::open_in_memory().expect("open state");
    let library = tempfile::tempdir().expect("library dir");
    let info_dir = library.path().join("images").join("EAGLE0000001.info");
    fs::create_dir_all(&info_dir).expect("info dir");
    let thumbnail = b"\x89PNG\r\n\x1a\nphoenix-thumbnail";
    fs::write(info_dir.join("_thumbnail.png"), thumbnail).expect("thumbnail");
    set_library_root(&state, library.path());
    seed_item(&state, 1, "EAGLE0000001", "thumb", "png", &[], &[]);
    let addr = spawn_daemon_with(state).await;

    let response = reqwest::get(rpc_url(addr, "/api/item/thumbnail?id=EAGLE0000001"))
        .await
        .expect("thumbnail request");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(
        response.bytes().await.expect("thumbnail body").as_ref(),
        thumbnail.as_slice()
    );
}

#[tokio::test]
async fn item_thumbnail_revalidates_with_etag_and_304() {
    let state = DaemonState::open_in_memory().expect("open state");
    let library = tempfile::tempdir().expect("library dir");
    let info_dir = library.path().join("images").join("EAGLE0000001.info");
    fs::create_dir_all(&info_dir).expect("info dir");
    fs::write(info_dir.join("metadata.json"), b"{}").expect("meta");
    fs::write(info_dir.join("pic.png"), png_bytes(8, 8)).expect("original");
    fs::write(info_dir.join("pic_thumbnail.png"), png_bytes(2, 2)).expect("thumbnail");
    set_library_root(&state, library.path());
    seed_item(&state, 1, "EAGLE0000001", "pic", "png", &[], &[]);
    let addr = spawn_daemon_with(state).await;
    let client = reqwest::Client::new();
    let url = rpc_url(addr, "/api/item/thumbnail?id=EAGLE0000001");

    let first = client.get(&url).send().await.expect("first");
    assert_eq!(first.status(), StatusCode::OK);
    let etag = first
        .headers()
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .expect("etag on 200")
        .to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
    assert_eq!(first.bytes().await.expect("body").as_ref(), png_bytes(2, 2));

    for validator in [
        etag.clone(),
        format!("W/{etag}"),
        format!("\"other\", {etag}"),
    ] {
        let cached = client
            .get(&url)
            .header(header::IF_NONE_MATCH, &validator)
            .send()
            .await
            .expect("revalidate");
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED, "{validator}");
        let headers = cached.headers();
        assert_eq!(
            headers.get(header::ETAG).and_then(|v| v.to_str().ok()),
            Some(etag.as_str())
        );
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, max-age=3600")
        );
        assert_eq!(
            headers
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert!(headers.get(header::CONTENT_TYPE).is_none());
        assert!(cached.bytes().await.expect("empty").is_empty());
    }

    // A validator on a second `If-None-Match` header line counts too.
    let split = client
        .get(&url)
        .header(header::IF_NONE_MATCH, "\"other\"")
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .expect("two header lines");
    assert_eq!(split.status(), StatusCode::NOT_MODIFIED);

    let stale = client
        .get(&url)
        .header(header::IF_NONE_MATCH, "\"stale-1\"")
        .send()
        .await
        .expect("stale");
    assert_eq!(stale.status(), StatusCode::OK);

    // A rewritten thumbnail (different length) gets a new validator and a full body.
    fs::write(info_dir.join("pic_thumbnail.png"), png_bytes(3, 3)).expect("rewrite");
    let changed = client
        .get(&url)
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .expect("changed");
    assert_eq!(changed.status(), StatusCode::OK);
    assert_ne!(
        changed
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok()),
        Some(etag.as_str())
    );
    assert_eq!(
        changed.bytes().await.expect("body").as_ref(),
        png_bytes(3, 3)
    );
}

#[tokio::test]
async fn item_thumbnail_and_original_resolve_numeric_and_all_digit_eagle_ids() {
    let state = DaemonState::open_in_memory().expect("open state");
    let library = tempfile::tempdir().expect("library dir");
    for (eagle, body) in [("EAGLE0000001", "first"), ("1", "digits")] {
        let dir = library.path().join("images").join(format!("{eagle}.info"));
        fs::create_dir_all(&dir).expect("info");
        fs::write(dir.join("metadata.json"), b"{}").expect("meta");
        fs::write(dir.join("pic.png"), format!("{body}-original")).expect("orig");
        fs::write(dir.join("pic_thumbnail.png"), format!("{body}-thumb")).expect("thumb");
    }
    set_library_root(&state, library.path());
    seed_item(&state, 1, "EAGLE0000001", "pic", "png", &[], &[]);
    seed_item(&state, 2, "1", "pic", "png", &[], &[]);
    let addr = spawn_daemon_with(state).await;
    let body = |path: String| async move {
        let response = reqwest::get(rpc_url(addr, &path)).await.expect("request");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        String::from_utf8(response.bytes().await.expect("body").to_vec()).expect("utf8")
    };
    // `1` is item 2's Eagle id, which wins over item 1's numeric id.
    assert_eq!(
        body("/api/item/thumbnail?id=1".into()).await,
        "digits-thumb"
    );
    assert_eq!(
        body("/api/item/original?id=1".into()).await,
        "digits-original"
    );
    assert_eq!(
        body("/api/item/thumbnail?id=EAGLE0000001".into()).await,
        "first-thumb"
    );
    // Item 2 by numeric id.
    assert_eq!(
        body("/api/item/thumbnail?id=2".into()).await,
        "digits-thumb"
    );
    let (status, _) = get_json(addr, "/api/item/thumbnail?id=nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[cfg(unix)]
#[tokio::test]
async fn item_thumbnail_rejects_symlinks_that_escape_the_item_directory() {
    let state = DaemonState::open_in_memory().expect("open state");
    let library = tempfile::tempdir().expect("library dir");
    let outside = tempfile::tempdir().expect("outside dir");
    fs::write(outside.path().join("secret.png"), png_bytes(2, 2)).expect("secret");
    let images = library.path().join("images");

    // A probed sidecar that is a symlink to a file outside the item directory.
    let sidecar_dir = images.join("EAGLELINK001.info");
    fs::create_dir_all(&sidecar_dir).expect("info");
    fs::write(sidecar_dir.join("metadata.json"), b"{}").expect("meta");
    fs::write(sidecar_dir.join("pic.png"), png_bytes(4, 4)).expect("orig");
    std::os::unix::fs::symlink(
        outside.path().join("secret.png"),
        sidecar_dir.join("pic_thumbnail.png"),
    )
    .expect("sidecar link");

    // A whole `.info` directory that is a symlink to a directory outside the library.
    let outside_info = outside.path().join("stolen.info");
    fs::create_dir_all(&outside_info).expect("outside info");
    fs::write(outside_info.join("pic_thumbnail.png"), png_bytes(2, 2)).expect("thumb");
    std::os::unix::fs::symlink(&outside_info, images.join("EAGLELINK002.info")).expect("dir link");

    set_library_root(&state, library.path());
    seed_item(&state, 1, "EAGLELINK001", "pic", "png", &[], &[]);
    seed_item(&state, 2, "EAGLELINK002", "pic", "png", &[], &[]);
    let addr = spawn_daemon_with(state).await;

    let (status, _) = get_json(addr, "/api/item/thumbnail?id=EAGLELINK001").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = get_json(addr, "/api/item/thumbnail?id=EAGLELINK002").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get_json(addr, "/api/item/original?id=EAGLELINK002").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn eagle_item_thumbnail_without_library_root_is_not_found() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_item(&state, 1, "EAGLE0000001", "thumb", "png", &[], &[]);
    let addr = spawn_daemon_with(state).await;

    let (status, body) = get_json(addr, "/api/item/thumbnail?id=1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["status"], json!("error"));
}

#[tokio::test]
async fn eagle_item_thumbnail_prefers_named_sidecar_and_skips_raw_videos() {
    let state = DaemonState::open_in_memory().expect("open state");
    let library = tempfile::tempdir().expect("library dir");
    let img_dir = library.path().join("images").join("EAGLEIMG0001.info");
    fs::create_dir_all(&img_dir).expect("img dir");
    fs::write(img_dir.join("metadata.json"), b"{}").expect("meta");
    fs::write(img_dir.join("hero.png"), b"full-original-image").expect("orig");
    fs::write(img_dir.join("hero_thumbnail.png"), b"small-sidecar-thumb").expect("thumb");

    let vid_dir = library.path().join("images").join("EAGLEVID0001.info");
    fs::create_dir_all(&vid_dir).expect("vid dir");
    fs::write(vid_dir.join("metadata.json"), b"{}").expect("meta");
    fs::write(vid_dir.join("clip.mp4"), b"huge-video-bytes").expect("video");

    set_library_root(&state, library.path());
    seed_item(&state, 1, "EAGLEIMG0001", "hero", "png", &[], &[]);
    seed_item(&state, 2, "EAGLEVID0001", "clip", "mp4", &[], &[]);
    {
        let db = state.db.lock().expect("lock db");
        db.conn()
            .execute("UPDATE items SET kind = 'video' WHERE id = 2", [])
            .expect("mark video");
    }
    let addr = spawn_daemon_with(state).await;

    let img_res = reqwest::get(rpc_url(addr, "/api/item/thumbnail?id=EAGLEIMG0001"))
        .await
        .expect("img thumb");
    assert_eq!(img_res.status(), StatusCode::OK);
    assert_eq!(
        img_res.bytes().await.expect("bytes").as_ref(),
        b"small-sidecar-thumb"
    );

    let vid_res = reqwest::get(rpc_url(addr, "/api/item/thumbnail?id=EAGLEVID0001"))
        .await
        .expect("vid thumb");
    assert_eq!(vid_res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn eagle_item_update_preserves_existing_tag_group_id() {
    let state = DaemonState::open_in_memory().expect("open state");
    {
        let mut db = state.db.lock().expect("lock db");
        let gid = db
            .upsert_tag_group(&phoenix_core::TagGroup {
                id: phoenix_core::TagGroupId(0),
                name: "Style".to_string(),
                color_hex: "#14b8a6".to_string(),
                collapsed_by_default: false,
            })
            .expect("group");
        db.upsert_tag(&phoenix_core::Tag {
            id: TagId(0),
            name: "cinematic".to_string(),
            group_id: Some(gid),
            parent_id: None,
        })
        .expect("grouped tag");
    }
    seed_item(&state, 1, "EAGLETAG0001", "shot", "png", &[], &[]);
    let addr = spawn_daemon_with(state.clone()).await;

    let (status, info) = get_json(addr, "/api/library/info").await;
    assert_eq!(status, StatusCode::OK);
    let group = &info["data"]["tagGroups"][0];
    assert_eq!(group["name"], "Style");
    assert_eq!(group["color"], "#14b8a6");
    assert_eq!(group["tags"], json!(["cinematic"]));
    assert!(info["data"]["tagsGroups"][0].get("tags").is_none());

    let client = reqwest::Client::new();
    let res = client
        .post(rpc_url(addr, "/api/item/update"))
        .json(&json!({ "id": "EAGLETAG0001", "tags": ["cinematic"] }))
        .send()
        .await
        .expect("update");
    assert_eq!(res.status(), StatusCode::OK);

    let db = state.db.lock().expect("lock db");
    let gid: Option<u32> = db
        .conn()
        .query_row(
            "SELECT group_id FROM tags WHERE name = 'cinematic'",
            [],
            |row| row.get(0),
        )
        .expect("group_id");
    assert!(gid.is_some(), "existing tag group_id must be preserved");
}

// ---------------------------------------------------------------------------------------------
// Original streaming
// ---------------------------------------------------------------------------------------------

struct OriginalFixture {
    addr: SocketAddr,
    bytes: Vec<u8>,
    _library: tempfile::TempDir,
    _data: tempfile::TempDir,
}

async fn original_fixture(from_uploads: bool) -> OriginalFixture {
    let library = tempfile::tempdir().expect("library dir");
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    set_library_root(&state, library.path());
    let bytes = pattern_bytes(1000);
    let root = if from_uploads {
        data.path().join("uploads")
    } else {
        library.path().join("images")
    };
    let info_dir = root.join("EAGLEVID0001.info");
    fs::create_dir_all(&info_dir).expect("info dir");
    fs::write(info_dir.join("metadata.json"), b"{}").expect("metadata");
    fs::write(info_dir.join("clip.mp4"), &bytes).expect("video");
    fs::write(info_dir.join("clip_thumbnail.png"), b"thumb").expect("thumb");
    seed_item(&state, 1, "EAGLEVID0001", "clip", "mp4", &[], &[]);
    sql(&state, "UPDATE items SET kind = 'video' WHERE id = 1");
    OriginalFixture {
        addr: spawn_daemon_with(state).await,
        bytes,
        _library: library,
        _data: data,
    }
}

async fn fetch_original(fixture: &OriginalFixture, headers: &[(&str, &str)]) -> reqwest::Response {
    let mut request =
        reqwest::Client::new().get(rpc_url(fixture.addr, "/api/item/original?id=EAGLEVID0001"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.send().await.expect("original request")
}

fn header_text(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn original_streams_full_file_with_validators() {
    for from_uploads in [false, true] {
        let fixture = original_fixture(from_uploads).await;
        let response = fetch_original(&fixture, &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header_text(&response, "content-type"), "video/mp4");
        assert_eq!(header_text(&response, "accept-ranges"), "bytes");
        assert_eq!(header_text(&response, "content-length"), "1000");
        assert_eq!(
            header_text(&response, "cache-control"),
            "private, max-age=3600"
        );
        let etag = header_text(&response, "etag");
        assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
        assert_eq!(
            response.bytes().await.expect("body").as_ref(),
            fixture.bytes
        );

        let cached = fetch_original(&fixture, &[("If-None-Match", &etag)]).await;
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(header_text(&cached, "etag"), etag);
        assert_eq!(header_text(&cached, "content-type"), "");

        // A range answered from the same opened handle still starts at its offset, after the
        // first bytes were read to sniff the type.
        let tail = fetch_original(&fixture, &[("Range", "bytes=3-")]).await;
        assert_eq!(tail.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(header_text(&tail, "content-type"), "video/mp4");
        assert_eq!(
            tail.bytes().await.expect("body").as_ref(),
            &fixture.bytes[3..]
        );
    }
}

#[tokio::test]
async fn original_serves_single_suffix_and_open_ended_ranges() {
    let fixture = original_fixture(false).await;

    let response = fetch_original(&fixture, &[("Range", "bytes=10-19")]).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_text(&response, "content-range"), "bytes 10-19/1000");
    assert_eq!(header_text(&response, "content-length"), "10");
    assert_eq!(header_text(&response, "accept-ranges"), "bytes");
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        &fixture.bytes[10..20]
    );

    let response = fetch_original(&fixture, &[("Range", "bytes=-5")]).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        header_text(&response, "content-range"),
        "bytes 995-999/1000"
    );
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        &fixture.bytes[995..]
    );

    let response = fetch_original(&fixture, &[("Range", "bytes=990-")]).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        header_text(&response, "content-range"),
        "bytes 990-999/1000"
    );
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        &fixture.bytes[990..]
    );

    // An end past the file is clamped.
    let response = fetch_original(&fixture, &[("Range", "bytes=900-5000")]).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        header_text(&response, "content-range"),
        "bytes 900-999/1000"
    );
}

#[tokio::test]
async fn original_rejects_unsatisfiable_ranges_with_416() {
    let fixture = original_fixture(false).await;
    for range in [
        "bytes=2000-",
        "bytes=1000-1001",
        "bytes=9-3",
        "bytes=-0",
        "bytes=x-y",
    ] {
        let response = fetch_original(&fixture, &[("Range", range)]).await;
        assert_eq!(
            response.status(),
            StatusCode::RANGE_NOT_SATISFIABLE,
            "{range}"
        );
        assert_eq!(header_text(&response, "content-range"), "bytes */1000");
    }
}

#[tokio::test]
async fn original_if_range_mismatch_falls_back_to_full_file() {
    let fixture = original_fixture(false).await;
    let response = fetch_original(
        &fixture,
        &[("Range", "bytes=0-9"), ("If-Range", "\"stale\"")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.expect("body").len(), 1000);
}

#[tokio::test]
async fn original_detects_image_type_from_magic_bytes_and_unknown_ext() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let info = data.path().join("uploads").join("EAGLEIMG0001.info");
    fs::create_dir_all(&info).expect("dir");
    fs::write(info.join("pic.jpg"), png_bytes(8, 8)).expect("png named jpg");
    seed_item(&state, 1, "EAGLEIMG0001", "pic", "jpg", &[], &[]);
    let info2 = data.path().join("uploads").join("EAGLEBIN0001.info");
    fs::create_dir_all(&info2).expect("dir");
    fs::write(info2.join("blob.xyz"), b"plain bytes").expect("blob");
    seed_item(&state, 2, "EAGLEBIN0001", "blob", "xyz", &[], &[]);
    let addr = spawn_daemon_with(state).await;

    let response = reqwest::get(rpc_url(addr, "/api/item/original?id=EAGLEIMG0001"))
        .await
        .expect("request");
    assert_eq!(header_text(&response, "content-type"), "image/png");
    let response = reqwest::get(rpc_url(addr, "/api/item/original?id=2"))
        .await
        .expect("request");
    assert_eq!(
        header_text(&response, "content-type"),
        "application/octet-stream"
    );
    let response = reqwest::get(rpc_url(addr, "/api/item/original?id=nope"))
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn original_refuses_item_ids_that_are_not_directory_names() {
    let state = DaemonState::open_in_memory().expect("open state");
    let library = tempfile::tempdir().expect("library");
    set_library_root(&state, library.path());
    seed_item(&state, 1, "../escape", "x", "png", &[], &[]);
    let addr = spawn_daemon_with(state).await;
    let response = reqwest::get(rpc_url(addr, "/api/item/original?id=1"))
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn thumbnail_sniffs_webp_stored_as_png() {
    let state = DaemonState::open_in_memory().expect("open state");
    let library = tempfile::tempdir().expect("library dir");
    let info_dir = library.path().join("images").join("EAGLE0000001.info");
    fs::create_dir_all(&info_dir).expect("info dir");
    let mut webp = b"RIFF\x20\0\0\0WEBPVP8 ".to_vec();
    webp.extend_from_slice(&[0u8; 24]);
    fs::write(info_dir.join("_thumbnail.png"), &webp).expect("thumbnail");
    set_library_root(&state, library.path());
    seed_item(&state, 1, "EAGLE0000001", "thumb", "png", &[], &[]);
    let addr = spawn_daemon_with(state).await;

    let response = reqwest::get(rpc_url(addr, "/api/item/thumbnail?id=EAGLE0000001"))
        .await
        .expect("thumbnail request");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "content-type"), "image/webp");
    assert_eq!(response.bytes().await.expect("body").as_ref(), webp);
}

// ---------------------------------------------------------------------------------------------
// Rich list, folders, update, delta
// ---------------------------------------------------------------------------------------------

fn tree_state() -> DaemonState {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_tree(&state);
    state
}

fn seed_tree(state: &DaemonState) {
    seed_folder(state, 1, Some("ROOT"), "Root", None);
    seed_folder(state, 2, Some("CHILD"), "Child", Some(FolderId(1)));
    seed_folder(state, 3, Some("GRAND"), "Grand", Some(FolderId(2)));
    seed_folder(state, 4, Some("OTHER"), "Other", None);
    seed_item(state, 1, "ITEMROOT", "root-pic", "jpg", &[], &[FolderId(1)]);
    seed_item(
        state,
        2,
        "ITEMCHILD",
        "child-pic",
        "png",
        &["cat"],
        &[FolderId(2)],
    );
    seed_item(
        state,
        3,
        "ITEMGRAND",
        "grand-clip",
        "mp4",
        &["cat", "dog"],
        &[FolderId(3)],
    );
    seed_item(
        state,
        4,
        "ITEMOTHER",
        "other-pic",
        "jpg",
        &[],
        &[FolderId(4)],
    );
    sql(
        state,
        "UPDATE items SET kind = 'video', size_bytes = 9000, duration_ms = 4200, width = 1920, height = 1080 WHERE id = 3;
         UPDATE items SET favourite = 1, rating = 5, seen = 1, width = 50, height = 90, created_at_ms = 3000 WHERE id = 2;
         UPDATE items SET width = 70, height = 70, created_at_ms = 500 WHERE id = 4;
         INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin) VALUES (2, 0, 255, 0, 16, 0.6, 3);",
    );
}

#[tokio::test]
async fn item_list_carries_rich_fields() {
    let addr = spawn_daemon_with(tree_state()).await;
    let (status, body) = get_json(addr, "/api/item/info?id=ITEMCHILD").await;
    assert_eq!(status, StatusCode::OK);
    let item = &body["data"];
    assert_eq!(item["id"], json!("ITEMCHILD"));
    assert_eq!(item["eagleId"], json!("ITEMCHILD"));
    assert_eq!(item["numericId"], json!(2));
    assert_eq!(item["kind"], json!("image"));
    assert_eq!(item["ext"], json!("png"));
    assert_eq!(item["size"], json!(1234));
    assert_eq!(
        (item["width"].clone(), item["height"].clone()),
        (json!(50), json!(90))
    );
    assert_eq!(item["durationMs"], json!(null));
    assert_eq!(item["star"], json!(5));
    assert_eq!(item["favourite"], json!(true));
    assert_eq!(item["seen"], json!(true));
    assert_eq!(item["tags"], json!(["cat"]));
    assert_eq!(item["folders"], json!(["CHILD"]));
    assert_eq!(item["palettes"], json!(["#ff0010"]));
    assert_eq!(item["annotation"], json!(""));
    assert_eq!(item["url"], json!(""));
    assert_eq!(item["modificationTime"], json!(2_000));
    assert_eq!(item["btime"], json!(3_000));
    assert_eq!(item["isDeleted"], json!(false));

    let (_, video) = get_json(addr, "/api/item/info?id=3").await;
    assert_eq!(video["data"]["kind"], json!("video"));
    assert_eq!(video["data"]["durationMs"], json!(4200));
}

#[tokio::test]
async fn item_list_filters_recursively_and_by_attribute() {
    let state = tree_state();
    let addr = spawn_daemon_with(state.clone()).await;
    let list = |query: &'static str| async move {
        let (status, body) = get_json(addr, &format!("/api/item/list?{query}")).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        let mut ids = ids_of(&body["data"]);
        ids.sort();
        ids
    };

    assert_eq!(list("folders=ROOT").await, ["ITEMROOT"]);
    assert_eq!(
        list("folders=ROOT&includeSubfolders=true").await,
        ["ITEMCHILD", "ITEMGRAND", "ITEMROOT"]
    );
    assert_eq!(
        list("folders=CHILD&includeSubfolders=true").await,
        ["ITEMCHILD", "ITEMGRAND"]
    );
    assert_eq!(
        list("folders=ROOT,OTHER&includeSubfolders=false").await,
        ["ITEMOTHER", "ITEMROOT"]
    );
    assert_eq!(list("kind=video").await, ["ITEMGRAND"]);
    assert_eq!(list("favourite=true").await, ["ITEMCHILD"]);
    assert_eq!(
        list("unseen=true").await,
        ["ITEMGRAND", "ITEMOTHER", "ITEMROOT"]
    );
    assert_eq!(list("unseen=false").await, ["ITEMCHILD"]);
    assert_eq!(list("minRating=4").await, ["ITEMCHILD"]);
    assert_eq!(list("orientation=portrait").await, ["ITEMCHILD"]);
    assert_eq!(
        list("orientation=landscape").await,
        ["ITEMGRAND", "ITEMROOT"]
    );
    assert_eq!(list("orientation=square").await, ["ITEMOTHER"]);
    assert_eq!(list("tags=cat,dog").await, ["ITEMGRAND"]);
    assert_eq!(
        list("ext=jpg,mp4").await,
        ["ITEMGRAND", "ITEMOTHER", "ITEMROOT"]
    );
    assert_eq!(
        list("dsl=shape:portrait%20rating:4%20%23cat").await,
        ["ITEMCHILD"]
    );
    assert_eq!(
        list("dsl=kind:video%20-%23nope%20before:2030-01-01").await,
        ["ITEMGRAND"]
    );
    assert!(list("dsl=after:2099-01-01").await.is_empty());
    assert_eq!(list("keyword=grand").await, ["ITEMGRAND"]);
    assert_eq!(list("dsl=grand%20ca").await, ["ITEMGRAND"]);
    let path = "/api/item/update-matching";
    let (_, preview) = post_json(addr, path, json!({"dsl":"#cat"})).await;
    assert_eq!(preview["data"]["count"], 2);
    assert_eq!(
        post_json(
            addr,
            path,
            json!({"dsl":"#cat","action":"seen","expected":3})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (status, started) = post_json(
        addr,
        path,
        json!({"dsl":"#cat","action":"seen","expected":2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    // The response starts a background edit. Only ITEMGRAND was unseen.
    let finished = wait_for_batch(addr, &state, &started["data"]["changeSetId"], "complete").await;
    assert_eq!(finished["changed"], 1, "{finished}");
    assert!(list("dsl=%23cat%20is:unseen").await.is_empty());
    assert_eq!(list("keyword=ca").await, ["ITEMCHILD", "ITEMGRAND"]);
    assert_eq!(
        list("folders=ROOT&includeSubfolders=true&kind=image&minRating=1").await,
        ["ITEMCHILD"]
    );
    let (status, _) = get_json(addr, "/api/item/list?kind=bogus").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn dsl_ext_and_sort_mean_what_they_mean_on_the_desktop() {
    let state = tree_state();
    // Every writer stores `ext` lowercase (`normalize_ext`), which lets the filter use the
    // extension index; the query side still folds case (`ext:JPEG`).
    sql(&state, "UPDATE items SET ext='jpeg' WHERE id=4");
    let addr = spawn_daemon_with(state).await;
    let ids = |query: &'static str| async move {
        let (status, body) = get_json(addr, &format!("/api/item/list?dsl={query}")).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        ids_of(&body["data"])
    };
    let sorted = |query: &'static str| async move {
        let mut found = ids(query).await;
        found.sort();
        found
    };
    // Case-folded on the query side, and jpg/jpeg are one format.
    assert_eq!(sorted("ext:jpg").await, ["ITEMOTHER", "ITEMROOT"]);
    assert_eq!(sorted("ext:JPEG").await, ["ITEMOTHER", "ITEMROOT"]);
    assert_eq!(
        sorted("ext:png%20ext:mp4").await,
        ["ITEMCHILD", "ITEMGRAND"]
    );
    assert_eq!(
        ids("sort:name").await,
        ["ITEMCHILD", "ITEMGRAND", "ITEMOTHER", "ITEMROOT"]
    );
    assert_eq!(ids("sort:size").await[0], "ITEMGRAND");
    assert_eq!(ids("sort:rating").await[0], "ITEMCHILD");
    assert_eq!(ids("sort:newest").await[0], "ITEMCHILD");
    assert_eq!(ids("sort:oldest").await[0], "ITEMOTHER");
}

#[test]
fn dsl_sort_terms_map_to_the_order_by_spelling_with_their_direction() {
    use phoenix_core::{SortDir::*, SortKey::*};
    assert_eq!(crate::api::dsl_order(Name, Asc), "NAME");
    assert_eq!(crate::api::dsl_order(Name, Desc), "-NAME");
    assert_eq!(crate::api::dsl_order(SizeBytes, Asc), "SIZE");
    assert_eq!(crate::api::dsl_order(Rating, Asc), "RATING");
    assert_eq!(crate::api::dsl_order(ModifiedAt, Desc), "-MODIFIED");
    assert_eq!(crate::api::dsl_order(CreatedAt, Asc), "CREATED");
    assert_eq!(crate::api::dsl_order(ManualFolderOrder, Asc), "MANUAL");
    assert_eq!(crate::api::dsl_order(ManualFolderOrder, Desc), "-MANUAL");
}

#[tokio::test]
async fn item_list_respects_manual_folder_order_positions() {
    let state = tree_state();
    // Place three items in folder 1 with explicit non-monotonic manual positions: 30, 10, 20.
    sql(
        &state,
        "DELETE FROM item_folders WHERE folder_id = 1;
         INSERT INTO item_folders (item_id, folder_id, position) VALUES
           (1, 1, 30),
           (2, 1, 10),
           (3, 1, 20);",
    );
    let addr = spawn_daemon_with(state).await;
    let (status, asc) = get_json(addr, "/api/item/list?folders=1&orderBy=MANUAL").await;
    assert_eq!(status, StatusCode::OK, "{asc}");
    assert_eq!(ids_of(&asc["data"]), ["ITEMCHILD", "ITEMGRAND", "ITEMROOT"]);

    let (status, desc) = get_json(addr, "/api/item/list?folders=1&orderBy=-MANUAL").await;
    assert_eq!(status, StatusCode::OK, "{desc}");
    assert_eq!(
        ids_of(&desc["data"]),
        ["ITEMROOT", "ITEMGRAND", "ITEMCHILD"]
    );
    assert_eq!(desc["data"][0]["folderPositions"]["ROOT"], 30);
    assert_eq!(desc["data"][1]["folderPositions"]["ROOT"], 20);
    assert_eq!(desc["data"][2]["folderPositions"]["ROOT"], 10);

    let (status, delta) = get_json(addr, "/api/sync/delta?limit=20").await;
    assert_eq!(status, StatusCode::OK, "{delta}");
    let root_item = delta["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "ITEMROOT")
        .expect("ITEMROOT in delta");
    assert_eq!(root_item["folderPositions"]["ROOT"], 30);
}

#[tokio::test]
async fn keyword_search_is_one_strategy_per_query_over_the_same_four_columns() {
    let state = tree_state();
    // The FTS table and the LIKE fallback must cover the same columns.
    let columns: Vec<String> = {
        let db = state.db.lock().unwrap();
        let mut stmt = db
            .conn()
            .prepare("SELECT name FROM pragma_table_info('items_fts') ORDER BY cid")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(columns, ["name", "annotation", "url", "tags_text"]);
    sql(
        &state,
        "UPDATE items SET annotation='Zebra crossing', url='https://x.test/qz' WHERE id=1",
    );
    let addr = spawn_daemon_with(state).await;
    let list = |query: &'static str| async move {
        let (_, body) = get_json(addr, &format!("/api/item/list?keyword={query}")).await;
        ids_of(&body["data"])
    };
    // Long tokens: the trigram index.
    assert_eq!(list("zebra").await, ["ITEMROOT"]);
    // A short token sends the whole query to LIKE: the long word is matched as a substring
    // in any of the four columns, exactly as before the phone.
    assert_eq!(list("qz").await, ["ITEMROOT"]);
    assert_eq!(list("zebra%20qz").await, ["ITEMROOT"]);
    assert_eq!(list("zebra%20cat").await, Vec::<String>::new());
    assert_eq!(list("pic%20ro").await, ["ITEMROOT"]);
    // Structured searches narrow with the index and check short tokens on what is left.
    let structured = |query: &'static str| async move {
        let (_, body) = get_json(addr, &format!("/api/item/list?dsl={query}")).await;
        ids_of(&body["data"])
    };
    assert_eq!(structured("zebra%20qz").await, ["ITEMROOT"]);
    assert_eq!(structured("pic%20ro").await, ["ITEMROOT"]);
}

#[tokio::test]
async fn item_list_orders_by_every_key() {
    let addr = spawn_daemon_with(tree_state()).await;
    let ordered = |query: &'static str| async move {
        let (_, body) = get_json(addr, &format!("/api/item/list?{query}")).await;
        ids_of(&body["data"])
    };
    assert_eq!(
        ordered("orderBy=NAME").await,
        ["ITEMCHILD", "ITEMGRAND", "ITEMOTHER", "ITEMROOT"]
    );
    assert_eq!(
        ordered("orderBy=-NAME").await,
        ["ITEMROOT", "ITEMOTHER", "ITEMGRAND", "ITEMCHILD"]
    );
    assert_eq!(ordered("orderBy=-FILESIZE").await[0], "ITEMGRAND");
    assert_eq!(ordered("orderBy=-RATING").await[0], "ITEMCHILD");
    assert_eq!(ordered("orderBy=-CREATED").await[0], "ITEMCHILD");
    assert_eq!(ordered("orderBy=CREATED").await[0], "ITEMOTHER");
    assert_eq!(ordered("orderBy=MODIFIED").await.len(), 4);
    // RANDOM with a seed is stable across calls, so paging is consistent.
    let first = ordered("orderBy=RANDOM&seed=7").await;
    assert_eq!(first, ordered("orderBy=RANDOM&seed=7").await);
    let mut sorted = first.clone();
    sorted.sort();
    assert_eq!(sorted, ["ITEMCHILD", "ITEMGRAND", "ITEMOTHER", "ITEMROOT"]);
}

#[tokio::test]
async fn folder_list_reports_recursive_counts_children_and_covers() {
    let addr = spawn_daemon_with(tree_state()).await;
    let (status, body) = get_json(addr, "/api/folder/list").await;
    assert_eq!(status, StatusCode::OK);
    let folders = body["data"].as_array().expect("folders");
    let find = |id: &str| {
        folders
            .iter()
            .find(|folder| folder["id"] == json!(id))
            .unwrap_or_else(|| panic!("folder {id}"))
    };
    let root = find("ROOT");
    assert_eq!(root["itemCount"], json!(1));
    assert_eq!(root["imageCount"], json!(1));
    assert_eq!(root["recursiveItemCount"], json!(3));
    assert_eq!(root["childCount"], json!(1));
    assert_eq!(root["children"], json!(["CHILD"]));
    assert_eq!(root["parentId"], json!(null));
    assert_eq!(root["pinned"], json!(false));
    assert_eq!(root["coverItemId"], json!("ITEMROOT"));
    let child = find("CHILD");
    assert_eq!(child["recursiveItemCount"], json!(2));
    assert_eq!(child["parentId"], json!("ROOT"));
    assert_eq!(child["parent"], json!("ROOT"));
    assert_eq!(child["coverItemId"], json!("ITEMCHILD"));
    assert_eq!(find("GRAND")["recursiveItemCount"], json!(1));
    assert_eq!(find("OTHER")["recursiveItemCount"], json!(1));
    assert_eq!(root["modificationTime"], json!(5_000));
    assert_eq!(root["unseenCount"], json!(1));
    assert_eq!(child["unseenCount"], json!(0));
    let (status, mobile) = get_json(addr, "/api/library/info?mobile=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mobile["data"]["mobileDirectory"], true);
    assert_eq!(mobile["data"]["mobileSearchVersion"], 2);
    // Compact mobile=1 omits redundant Eagle-compat keys (`tagsGroups`, `children`, `parent`, `imageCount`)
    // while preserving every resolved folder field mobile consumes.
    assert!(mobile["data"].get("tagsGroups").is_none());
    let mobile_folders = mobile["data"]["folders"]
        .as_array()
        .expect("mobile folders");
    assert_eq!(mobile_folders.len(), folders.len());
    let find_mobile = |id: &str| {
        mobile_folders
            .iter()
            .find(|folder| folder["id"] == json!(id))
            .unwrap_or_else(|| panic!("mobile folder {id}"))
    };
    let m_root = find_mobile("ROOT");
    assert!(m_root.get("children").is_none());
    assert!(m_root.get("parent").is_none());
    assert!(m_root.get("imageCount").is_none());
    assert_eq!(m_root["itemCount"], json!(1));
    assert_eq!(m_root["recursiveItemCount"], json!(3));
    assert_eq!(m_root["childCount"], json!(1));
    assert_eq!(m_root["coverItemId"], json!("ITEMROOT"));
    assert_eq!(m_root["modificationTime"], json!(5_000));
    assert_eq!(m_root["unseenCount"], json!(1));
    let m_child = find_mobile("CHILD");
    assert_eq!(m_child["parentId"], json!("ROOT"));
    assert_eq!(m_child["recursiveItemCount"], json!(2));
    assert_eq!(m_child["coverItemId"], json!("ITEMCHILD"));
}

#[tokio::test]
async fn folder_cover_descends_into_children_when_folder_is_empty() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("EMPTYROOT"), "Empty", None);
    seed_folder(&state, 2, Some("LEAF"), "Leaf", Some(FolderId(1)));
    seed_item(&state, 1, "LEAFITEM", "leaf", "png", &[], &[FolderId(2)]);
    let addr = spawn_daemon_with(state).await;
    let (_, body) = get_json(addr, "/api/folder/list").await;
    let root = body["data"]
        .as_array()
        .expect("folders")
        .iter()
        .find(|folder| folder["id"] == json!("EMPTYROOT"))
        .expect("root");
    assert_eq!(root["itemCount"], json!(0));
    assert_eq!(root["recursiveItemCount"], json!(1));
    assert_eq!(root["coverItemId"], json!("LEAFITEM"));
}

#[tokio::test]
async fn folder_list_handles_tens_of_thousands_of_folders_and_parent_cycles() {
    let state = DaemonState::open_in_memory().expect("open state");
    {
        let db = state.db.lock().expect("lock db");
        db.conn()
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("pragma");
        let mut statement = String::from("BEGIN;");
        for id in 1..=55_000u32 {
            let parent = if id == 1 {
                "NULL".to_string()
            } else {
                (id / 2).to_string()
            };
            statement.push_str(&format!(
                "INSERT INTO folders (id, eagle_id, parent_id, name) VALUES ({id}, 'F{id}', {parent}, 'f{id}');"
            ));
        }
        // A two-folder parent cycle must not hang or panic.
        statement.push_str(
            "INSERT INTO folders (id, eagle_id, parent_id, name) VALUES (60001, 'CYA', 60002, 'a');
             INSERT INTO folders (id, eagle_id, parent_id, name) VALUES (60002, 'CYB', 60001, 'b');
             COMMIT;",
        );
        db.conn().execute_batch(&statement).expect("seed folders");
    }
    seed_item(
        &state,
        1,
        "DEEPITEM",
        "deep",
        "png",
        &[],
        &[FolderId(55_000)],
    );
    let addr = spawn_daemon_with(state).await;
    let started = std::time::Instant::now();
    let (status, body) = get_json(addr, "/api/folder/list").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "too slow"
    );
    let folders = body["data"].as_array().expect("folders");
    assert_eq!(folders.len(), 55_002);
    let root = folders
        .iter()
        .find(|f| f["id"] == json!("F1"))
        .expect("root");
    assert_eq!(root["recursiveItemCount"], json!(1));
    assert_eq!(root["coverItemId"], json!("DEEPITEM"));
}

/// The per-folder cover lookup `folders_with_covers` replaced, kept as a parity oracle.
fn legacy_folder_covers(
    db: &phoenix_db::PhoenixDb,
    folders: &[Folder],
) -> std::collections::HashMap<u32, String> {
    use rusqlite::OptionalExtension as _;
    let mut covers = std::collections::HashMap::new();
    let mut stored = db
        .conn()
        .prepare("SELECT eagle_id FROM items WHERE id = ?1 AND trashed_at_ms IS NULL")
        .expect("prepare cover item");
    let mut first = db
        .conn()
        .prepare(
            "SELECT i.eagle_id FROM item_folders ifr CROSS JOIN items i NOT INDEXED ON i.id = ifr.item_id
             WHERE ifr.folder_id = ?1 AND i.trashed_at_ms IS NULL
             ORDER BY ifr.position, ifr.item_id LIMIT 1",
        )
        .expect("prepare first folder item");
    for folder in folders {
        let mut cover: Option<String> = None;
        if let Some(item) = folder.cover_item_id {
            cover = stored
                .query_row([i64::from(item.0)], |row| row.get(0))
                .optional()
                .expect("query cover item");
        }
        if cover.is_none() && folder.item_count > 0 {
            cover = first
                .query_row([i64::from(folder.id.0)], |row| row.get(0))
                .optional()
                .expect("query first folder item");
        }
        if let Some(cover) = cover {
            covers.insert(folder.id.0, cover);
        }
    }
    covers
}

/// Raw seed with foreign keys off, so stored covers may also dangle.
fn seed_cover_edge_cases(state: &DaemonState) {
    let db = state.db.lock().expect("lock db");
    db.conn()
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             BEGIN;
             INSERT INTO folders (id, eagle_id, parent_id, name, cover_item_id) VALUES
                 (1, 'A', NULL, 'a', NULL),
                 (2, 'B', NULL, 'b', 4),
                 (3, 'C', NULL, 'c', 6),
                 (4, 'D', NULL, 'd', 1),
                 (5, 'E', NULL, 'e', 999),
                 (6, 'F', NULL, 'f', NULL),
                 (7, 'G', NULL, 'g', NULL),
                 (8, 'H', 7, 'h', NULL);
             INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                trashed_at_ms) VALUES
                 (1, 'I1', 'i', 'jpg', 'image', 1, 1, 9),
                 (2, 'I2', 'i', 'jpg', 'image', 1, 1, NULL),
                 (3, 'I3', 'i', 'jpg', 'image', 9, 9, NULL),
                 (4, 'I4', 'i', 'jpg', 'image', 1, 1, 9),
                 (5, 'I5', 'i', 'jpg', 'image', 1, 1, NULL),
                 (6, 'I6', 'i', 'jpg', 'image', 1, 1, NULL),
                 (7, 'I7', 'i', 'jpg', 'image', 1, 1, 9),
                 (8, 'I8', 'i', 'jpg', 'image', 1, 1, NULL);
             INSERT INTO item_folders (item_id, folder_id, position) VALUES
                 (1, 1, 0), (3, 1, 5), (2, 1, 5),
                 (4, 2, 0), (5, 2, 1),
                 (7, 6, 0),
                 (2, 8, 3), (8, 8, 2);
             COMMIT;
             PRAGMA foreign_keys = ON;",
        )
        .expect("seed cover edge cases");
}

#[tokio::test]
async fn folder_covers_cover_trashed_custom_empty_and_dangling_cases() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_cover_edge_cases(&state);
    {
        let db = state.db.lock().expect("lock db");
        let (folders, covers) = crate::api::folders_with_covers(&db).expect("covers");
        assert_eq!(folders, db.list_folders().expect("list"));
        assert_eq!(covers, legacy_folder_covers(&db, &folders));
    }
    let addr = spawn_daemon_with(state).await;
    let (status, body) = get_json(addr, "/api/folder/list").await;
    assert_eq!(status, StatusCode::OK);
    let cover_of = |body: &Value, id: &str| {
        body.as_array()
            .expect("folders")
            .iter()
            .find(|folder| folder["id"] == json!(id))
            .unwrap_or_else(|| panic!("folder {id}"))["coverItemId"]
            .clone()
    };
    let folders = &body["data"];
    // First active item by (position, item_id): trashed I1 is skipped, I2 wins the tie.
    assert_eq!(cover_of(folders, "A"), json!("I2"));
    // Trashed stored cover falls back to the first active item.
    assert_eq!(cover_of(folders, "B"), json!("I5"));
    // An active stored cover is used even outside the folder and with no items.
    assert_eq!(cover_of(folders, "C"), json!("I6"));
    // No active cover: the stored id is looked up among the resolved covers (here folder 1's)
    // and otherwise reported numerically. Kept for response parity.
    assert_eq!(cover_of(folders, "D"), json!("I2"));
    assert_eq!(cover_of(folders, "E"), json!("999"));
    // Only trashed items and no stored cover: no cover.
    assert_eq!(cover_of(folders, "F"), json!(null));
    // An empty folder borrows its child's cover.
    assert_eq!(cover_of(folders, "H"), json!("I8"));
    assert_eq!(cover_of(folders, "G"), json!("I8"));

    let (_, mobile) = get_json(addr, "/api/library/info?mobile=1").await;
    let mobile_folders = &mobile["data"]["folders"];
    for id in ["A", "B", "C", "D", "E", "F", "G", "H"] {
        assert_eq!(
            cover_of(mobile_folders, id),
            cover_of(folders, id),
            "mobile=1 cover parity for {id}"
        );
    }
    // The desktop info never resolves covers: stored ids stay numeric.
    let (_, desktop) = get_json(addr, "/api/library/info").await;
    let desktop = &desktop["data"]["folders"];
    assert_eq!(cover_of(desktop, "A"), json!(null));
    assert_eq!(cover_of(desktop, "B"), json!("4"));
    assert_eq!(cover_of(desktop, "D"), json!("1"));
    assert_eq!(cover_of(desktop, "G"), json!(null));
}

#[test]
fn folder_covers_match_the_per_folder_lookup_on_a_mixed_library() {
    let state = DaemonState::open_in_memory().expect("open state");
    let db = state.db.lock().expect("lock db");
    // Deterministic pseudo-random library: nested folders, trashed items, position ties,
    // items in several folders, and stored covers that are active, trashed or dangling.
    let mut seed: u64 = 0x5eed;
    let mut next = |bound: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % bound
    };
    let mut sql = String::from("PRAGMA foreign_keys = OFF; BEGIN;");
    for id in 1..=400u64 {
        let parent = if id <= 4 {
            "NULL".to_string()
        } else {
            (1 + next(id - 1)).to_string()
        };
        let cover = match next(4) {
            0 => (1 + next(2_000)).to_string(),
            1 => (2_000 + next(500)).to_string(),
            _ => "NULL".to_string(),
        };
        sql.push_str(&format!(
            "INSERT INTO folders (id, eagle_id, parent_id, name, cover_item_id)
             VALUES ({id}, 'F{id}', {parent}, 'f', {cover});"
        ));
    }
    for id in 1..=2_000u64 {
        let trashed = if next(5) == 0 { "7" } else { "NULL" };
        sql.push_str(&format!(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                trashed_at_ms)
             VALUES ({id}, 'I{id}', 'i', 'jpg', 'image', 1, 1, {trashed});"
        ));
        for _ in 0..next(3) {
            sql.push_str(&format!(
                "INSERT OR IGNORE INTO item_folders (item_id, folder_id, position)
                 VALUES ({id}, {}, {});",
                1 + next(400),
                next(6)
            ));
        }
    }
    sql.push_str("COMMIT; PRAGMA foreign_keys = ON;");
    db.conn().execute_batch(&sql).expect("seed library");

    let (folders, covers) = crate::api::folders_with_covers(&db).expect("covers");
    assert_eq!(folders, db.list_folders().expect("list"));
    let legacy = legacy_folder_covers(&db, &folders);
    assert_eq!(covers, legacy);
    // The fixture exercises every branch.
    let active_stored = folders
        .iter()
        .filter(|f| {
            f.cover_item_id
                .is_some_and(|c| covers.get(&f.id.0) == Some(&format!("I{}", c.0)))
        })
        .count();
    let fallback = folders
        .iter()
        .filter(|f| f.cover_item_id.is_some() && f.item_count > 0)
        .filter(|f| covers.get(&f.id.0) != Some(&format!("I{}", f.cover_item_id.unwrap().0)))
        .count();
    let uncovered = folders
        .iter()
        .filter(|f| !covers.contains_key(&f.id.0))
        .count();
    assert!(
        active_stored > 10 && fallback > 10 && uncovered > 0,
        "{active_stored} {fallback} {uncovered}"
    );
}

#[tokio::test]
async fn update_sets_favourite_seen_name_folders_and_trash() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("FOLDERAAAA"), "A", None);
    seed_folder(&state, 2, Some("FOLDERBBBB"), "B", None);
    seed_item(
        &state,
        1,
        "EAGLE0000001",
        "before",
        "jpg",
        &[],
        &[FolderId(1)],
    );
    let epoch_before = state.current_epoch();
    let addr = spawn_daemon_with(state.clone()).await;

    let (status, body) = post_json(
        addr,
        "/api/item/update",
        json!({
            "id": "EAGLE0000001",
            "favourite": true,
            "seen": true,
            "name": "after",
            "folders": ["FOLDERBBBB"],
            "star": 3,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["id"], json!("EAGLE0000001"));
    assert_eq!(data["updated"], json!(true));
    assert_eq!(data["favourite"], json!(true));
    assert_eq!(data["seen"], json!(true));
    assert_eq!(data["name"], json!("after"));
    assert_eq!(data["folders"], json!(["FOLDERBBBB"]));
    assert_eq!(data["star"], json!(3));
    assert!(data["modificationTime"].as_i64().expect("mtime") > 2_000);
    assert!(state.current_epoch() > epoch_before);

    let (_, listed) = get_json(addr, "/api/item/list?folders=FOLDERAAAA").await;
    assert!(listed["data"].as_array().expect("list").is_empty());

    let (status, body) = post_json(
        addr,
        "/api/item/update",
        json!({ "id": "1", "trash": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["isDeleted"], json!(true));
    let (_, listed) = get_json(addr, "/api/item/list").await;
    assert!(listed["data"].as_array().expect("list").is_empty());
    let (_, listed) = get_json(addr, "/api/item/list?includeTrashed=true").await;
    assert_eq!(listed["data"].as_array().expect("list").len(), 1);

    let (_, body) = post_json(
        addr,
        "/api/item/update",
        json!({ "id": "1", "trash": false }),
    )
    .await;
    assert_eq!(body["data"]["isDeleted"], json!(false));

    for bad in [
        json!({ "id": "1", "favourite": "yes" }),
        json!({ "id": "1", "name": "" }),
        json!({ "id": "1", "folders": ["does-not-exist"] }),
        json!({ "favourite": true }),
    ] {
        let (status, _) = post_json(addr, "/api/item/update", bad.clone()).await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
            "{bad}: {status}"
        );
    }
}

#[tokio::test]
async fn sync_after_future_dated_rename_includes_single_and_batch_edits() {
    let (addr, state) = tagger_daemon().await;
    sql(
        &state,
        "UPDATE items SET modified_at_ms=4000000000000 WHERE id=3",
    );
    let (status, body) = post_as(
        addr,
        "/api/item/update",
        PHONE,
        json!({"id":"EAGLE0000001","star":3}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = modified_at(&state, 1);
    assert!(first > 4_000_000_000_000);
    let (status, body) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({"ids":["EAGLE0000002"],"update":{"star":4}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(modified_at(&state, 2) > first);
    let local = spawn_daemon_with(state).await;
    let (status, page) = get_json(local, "/api/sync/delta?since=4000000000000&afterId=3").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        ids_of(&page["data"]["items"]),
        ["EAGLE0000001", "EAGLE0000002"]
    );
}

#[tokio::test]
async fn sync_delta_pages_by_modified_time_and_id() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("FOLDERAAAA"), "A", None);
    for id in 1..=5u32 {
        seed_item(
            &state,
            id,
            &format!("EAGLE{id:07}"),
            &format!("item{id}"),
            "png",
            &["t"],
            &[FolderId(1)],
        );
    }
    // Items 2 and 3 share a modification time, so the id half of the cursor matters.
    sql(
        &state,
        "UPDATE items SET modified_at_ms = 100 WHERE id = 4;
         UPDATE items SET modified_at_ms = 200 WHERE id IN (2, 3);
         UPDATE items SET modified_at_ms = 300 WHERE id = 1;
         UPDATE items SET modified_at_ms = 400, trashed_at_ms = 399 WHERE id = 5;
         UPDATE schema_meta SET value = '0' WHERE key = 'tombstones_since_ms';",
    );
    let addr = spawn_daemon_with(state).await;

    let (status, page) = get_json(addr, "/api/sync/delta?limit=2").await;
    assert_eq!(status, StatusCode::OK);
    let data = &page["data"];
    assert_eq!(ids_of(&data["items"]), ["EAGLE0000004", "EAGLE0000002"]);
    assert_eq!(data["hasMore"], json!(true));
    assert_eq!(data["nextSince"], json!(200));
    assert_eq!(data["nextAfterId"], json!(2));
    assert!(data["serverEpoch"].as_u64().expect("epoch") >= 1);
    let first = &data["items"][0];
    assert_eq!(first["eagleId"], json!("EAGLE0000004"));
    assert_eq!(first["numericId"], json!(4));
    assert_eq!(first["modifiedAt"], json!(100));
    assert_eq!(first["createdAt"], json!(1_000));
    assert_eq!(first["trashed"], json!(false));
    assert_eq!(first["tags"], json!(["t"]));
    assert_eq!(first["folders"], json!(["FOLDERAAAA"]));
    assert_eq!(first["palettes"], json!([]));

    let (_, page) = get_json(addr, "/api/sync/delta?limit=2&since=200&afterId=2").await;
    let data = &page["data"];
    assert_eq!(ids_of(&data["items"]), ["EAGLE0000003", "EAGLE0000001"]);
    assert_eq!(data["hasMore"], json!(true));

    let (_, page) = get_json(
        addr,
        &format!(
            "/api/sync/delta?limit=2&since={}&afterId={}",
            data["nextSince"], data["nextAfterId"]
        ),
    )
    .await;
    let data = &page["data"];
    assert_eq!(ids_of(&data["items"]), ["EAGLE0000005"]);
    assert_eq!(data["items"][0]["trashed"], json!(true));
    assert_eq!(data["hasMore"], json!(false));

    // A drained cursor stays put and reports nothing new.
    let (_, page) = get_json(addr, "/api/sync/delta?since=400&afterId=5").await;
    assert!(page["data"]["items"].as_array().expect("items").is_empty());
    assert_eq!(page["data"]["nextSince"], json!(400));
    assert_eq!(page["data"]["nextAfterId"], json!(5));
    assert_eq!(page["data"]["hasMore"], json!(false));

    let (status, _) = get_json(addr, "/api/sync/delta?since=abc").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn sync_delta_reports_hard_deleted_items_so_clients_can_drop_them() {
    let state = DaemonState::open_in_memory().expect("open state");
    for id in 1..=3u32 {
        seed_item(
            &state,
            id,
            &format!("EAGLE{id:07}"),
            &format!("item{id}"),
            "png",
            &[],
            &[],
        );
    }
    sql(
        &state,
        "UPDATE items SET modified_at_ms = 100 WHERE id IN (1, 2, 3);
         DELETE FROM items WHERE id = 2;
         DELETE FROM items WHERE id = 3;
         UPDATE deleted_items SET deleted_at_ms = 5000 WHERE item_id = 2;
         UPDATE deleted_items SET deleted_at_ms = 6000 WHERE item_id = 3;
         UPDATE schema_meta SET value = '0' WHERE key = 'tombstones_since_ms';
         INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
         VALUES (3, 'EAGLE0000003', 'back', 'png', 'image', 1, 100, '');",
    );
    let addr = spawn_daemon_with(state).await;

    // A first sync has no cursor: it receives the live items and nothing to remove.
    let (_, page) = get_json(addr, "/api/sync/delta").await;
    assert_eq!(page["data"]["deletedIds"], json!([]));

    // A later sync learns about item 2 (item 3 was re-created, so it is not reported).
    let (_, page) = get_json(addr, "/api/sync/delta?since=1000&afterId=0").await;
    let data = &page["data"];
    assert_eq!(data["deletedIds"], json!(["EAGLE0000002"]));
    assert_eq!(data["hasMore"], json!(false));
    assert_eq!(
        data["nextSince"],
        json!(5000),
        "the cursor moves past the reported deletion"
    );

    // The advanced cursor no longer repeats it.
    let (_, page) = get_json(addr, "/api/sync/delta?since=5000&afterId=0").await;
    assert_eq!(page["data"]["deletedIds"], json!([]));
}

#[tokio::test]
async fn sync_delta_sends_a_pruned_cursor_back_to_a_full_sync() {
    let state = DaemonState::open_in_memory().expect("open state");
    for id in 1..=3u32 {
        seed_item(
            &state,
            id,
            &format!("EAGLE{id:07}"),
            &format!("item{id}"),
            "png",
            &[],
            &[],
        );
    }
    // Tombstones before 9000 were pruned; every item is older than that.
    sql(
        &state,
        "UPDATE items SET modified_at_ms = 100 * id;
         UPDATE schema_meta SET value = '9000' WHERE key = 'tombstones_since_ms';",
    );
    let addr = spawn_daemon_with(state).await;

    // An incremental sync from before the floor may have missed deletions.
    let (status, body) = get_json(
        addr,
        "/api/sync/delta?since=100&afterId=1&checkTombstones=1",
    )
    .await;
    assert_eq!(status, StatusCode::GONE, "{body}");
    // Without the opt-in (an older app, or a full sync's later pages) the page is served.
    let (status, page) = get_json(addr, "/api/sync/delta?since=100&afterId=1&limit=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["data"]["hasMore"], json!(true));
    assert_eq!(
        page["data"]["nextSince"],
        json!(200),
        "a page in the middle keeps the item cursor"
    );

    // A full sync ends at the floor, so the next incremental sync is accepted.
    let (_, page) = get_json(addr, "/api/sync/delta").await;
    let data = &page["data"];
    assert_eq!(ids_of(&data["items"]).len(), 3);
    assert_eq!(data["hasMore"], json!(false));
    assert_eq!(data["nextSince"], json!(9000));
    assert_eq!(data["nextAfterId"], json!(0));
    let (status, page) = get_json(
        addr,
        "/api/sync/delta?since=9000&afterId=0&checkTombstones=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(page["data"]["items"].as_array().expect("items").is_empty());
}

#[tokio::test]
async fn sync_delta_preserves_tombstones_across_multi_page_syncs_without_duplicates() {
    let state = DaemonState::open_in_memory().expect("open state");
    for id in 1..=7u32 {
        seed_item(
            &state,
            id,
            &format!("EAGLE{id:07}"),
            &format!("item{id}"),
            "png",
            &[],
            &[],
        );
    }
    // Cursor starts at 1000. Item 6 is deleted at 1500, items 1..=5 are bulk-edited at 2000
    // (spanning 3 pages at limit=2), and item 7 is deleted at 2500.
    sql(
        &state,
        "UPDATE items SET modified_at_ms = 2000 WHERE id IN (1, 2, 3, 4, 5);
         DELETE FROM items WHERE id = 6;
         DELETE FROM items WHERE id = 7;
         UPDATE deleted_items SET deleted_at_ms = 1500 WHERE item_id = 6;
         UPDATE deleted_items SET deleted_at_ms = 2500 WHERE item_id = 7;
         UPDATE schema_meta SET value = '0' WHERE key = 'tombstones_since_ms';",
    );
    let addr = spawn_daemon_with(state).await;

    // Page 1: since=1000 -> page_end=2000, returns items 1,2 and tombstone for item 6 (1500).
    let (_, page1) = get_json(addr, "/api/sync/delta?since=1000&afterId=0&limit=2").await;
    let d1 = &page1["data"];
    assert_eq!(d1["hasMore"], json!(true));
    assert_eq!(d1["deletedIds"], json!(["EAGLE0000006"]));
    assert_eq!(d1["nextSince"], json!(2000));
    let after1 = d1["nextAfterId"].as_u64().expect("after1");

    // Page 2: since=2000 -> page_end=2000, returns items 3,4 and NO duplicate tombstones.
    let (_, page2) = get_json(
        addr,
        &format!("/api/sync/delta?since=2000&afterId={after1}&limit=2"),
    )
    .await;
    let d2 = &page2["data"];
    assert_eq!(d2["hasMore"], json!(true));
    assert_eq!(d2["deletedIds"], json!([]));
    let after2 = d2["nextAfterId"].as_u64().expect("after2");

    // Page 3 (final): since=2000 -> returns item 5 and tombstone for item 7 (2500).
    let (_, page3) = get_json(
        addr,
        &format!("/api/sync/delta?since=2000&afterId={after2}&limit=2"),
    )
    .await;
    let d3 = &page3["data"];
    assert_eq!(d3["hasMore"], json!(false));
    assert_eq!(d3["deletedIds"], json!(["EAGLE0000007"]));
    assert_eq!(d3["nextSince"], json!(2500));
    assert_eq!(d3["nextAfterId"], json!(0));

    // Following poll is completely drained.
    let (_, page4) = get_json(addr, "/api/sync/delta?since=2500&afterId=0&limit=2").await;
    assert_eq!(page4["data"]["items"], json!([]));
    assert_eq!(page4["data"]["deletedIds"], json!([]));
}

// ---------------------------------------------------------------------------------------------
// Upload
// ---------------------------------------------------------------------------------------------

fn listing(dir: &FsPath) -> Vec<String> {
    let mut names = Vec::new();
    fn walk(dir: &FsPath, base: &FsPath, names: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir").flatten() {
            let path = entry.path();
            names.push(
                path.strip_prefix(base)
                    .expect("prefix")
                    .to_string_lossy()
                    .to_string(),
            );
            if path.is_dir() {
                walk(&path, base, names);
            }
        }
    }
    walk(dir, dir, &mut names);
    names.sort();
    names
}

#[tokio::test]
async fn upload_writes_only_to_uploads_and_serves_original_and_thumbnail() {
    let data = tempfile::tempdir().expect("data dir");
    let library = tempfile::tempdir().expect("library dir");
    fs::create_dir_all(library.path().join("images")).expect("images");
    fs::write(library.path().join("metadata.json"), b"{}").expect("metadata");
    let library_before = listing(library.path());
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    set_library_root(&state, library.path());
    seed_folder(&state, 1, Some("FOLDERAAAA"), "Inbox", None);
    let epoch_before = state.current_epoch();
    let addr = spawn_daemon_with(state.clone()).await;

    let png = png_bytes(40, 20);
    let (status, body) = post_json(
        addr,
        "/api/item/upload",
        json!({
            "filename": "../../evil dir/Holiday Photo.PNG",
            "mimeType": "image/png",
            "folderId": "FOLDERAAAA",
            "tags": ["trip", "beach"],
            "annotation": "from phone",
            "dataBase64": base64::engine::general_purpose::STANDARD.encode(&png),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = &body["data"];
    assert_eq!(item["duplicate"], json!(false));
    assert_eq!(item["name"], json!("Holiday Photo"));
    assert_eq!(item["ext"], json!("png"));
    assert_eq!(item["kind"], json!("image"));
    assert_eq!(
        (item["width"].clone(), item["height"].clone()),
        (json!(40), json!(20))
    );
    assert_eq!(item["size"], json!(png.len()));
    assert_eq!(item["folders"], json!(["FOLDERAAAA"]));
    assert_eq!(item["annotation"], json!("from phone"));
    let mut tags: Vec<&str> = item["tags"]
        .as_array()
        .expect("tags")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    tags.sort();
    assert_eq!(tags, ["beach", "trip"]);
    assert!(!item["palettes"].as_array().expect("palettes").is_empty());
    assert!(state.current_epoch() > epoch_before);
    let id = item["id"].as_str().expect("id").to_string();
    // The perceptual hash is persisted on ingest (the same value the shared probe computes), so
    // the desktop's Similar duplicate mode sees uploads without waiting for its backfill.
    {
        let db = state.db.lock().expect("lock db");
        let stored: Option<i64> = db
            .conn()
            .query_row(
                "SELECT phash FROM items WHERE eagle_id = ?1",
                [id.as_str()],
                |r| r.get(0),
            )
            .expect("row");
        let expected = phoenix_media::ingest::probe_image(
            &phoenix_media::ingest::decode_oriented_bytes(&png).expect("decodes"),
        )
        .phash
        .expect("probe hashes the image");
        assert_eq!(stored.map(|p| p as u64), Some(expected));
    }

    // Original and thumbnail come from `<data_dir>/uploads/<id>.info/`; the path component of
    // the file name was dropped.
    let info = data.path().join("uploads").join(format!("{id}.info"));
    assert_eq!(
        fs::read(info.join("Holiday Photo.png")).expect("stored"),
        png
    );
    let response = reqwest::get(rpc_url(addr, &format!("/api/item/original?id={id}")))
        .await
        .expect("original");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "content-type"), "image/png");
    assert_eq!(response.bytes().await.expect("body").as_ref(), png);
    let response = reqwest::get(rpc_url(addr, &format!("/api/item/thumbnail?id={id}")))
        .await
        .expect("thumbnail");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "content-type"), "image/jpeg");

    // Searchable through FTS and listed in the folder.
    let (_, found) = get_json(addr, "/api/item/list?keyword=holiday").await;
    assert_eq!(ids_of(&found["data"]), std::slice::from_ref(&id));
    let (_, found) = get_json(addr, "/api/item/list?folders=FOLDERAAAA").await;
    assert_eq!(ids_of(&found["data"]), [id]);

    // The adopted library is untouched.
    assert_eq!(listing(library.path()), library_before);
}

#[tokio::test]
async fn uploaded_videos_get_dimensions_duration_and_a_jpeg_thumbnail() {
    let scratch = tempfile::tempdir().expect("scratch");
    let clip = scratch.path().join("clip.mp4");
    let rendered = phoenix_media::video::ffmpeg_available()
        && std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg("testsrc=size=64x48:rate=10")
            .args(["-t", "1", "-c:v", "mpeg4", "-pix_fmt", "yuv420p"])
            .arg(&clip)
            .status()
            .is_ok_and(|s| s.success())
        && std::process::Command::new("ffprobe")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
    if !rendered {
        eprintln!("skipping: ffmpeg/ffprobe not available");
        return;
    }
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state.clone()).await;
    let bytes = fs::read(&clip).expect("clip");
    let (status, body) = post_json(
        addr,
        "/api/item/upload",
        json!({
            "filename": "clip.mp4",
            "dataBase64": base64::engine::general_purpose::STANDARD.encode(&bytes),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = &body["data"];
    assert_eq!(item["kind"], json!("video"));
    assert_eq!(
        (item["width"].clone(), item["height"].clone()),
        (json!(64), json!(48))
    );
    let duration = item["durationMs"].as_i64().expect("duration probed");
    assert!((900..=1_100).contains(&duration), "{duration}");
    let id = item["id"].as_str().expect("id").to_string();
    let info = data.path().join("uploads").join(format!("{id}.info"));
    assert!(
        info.join("clip_thumbnail.jpg").is_file(),
        "JPEG poster written"
    );
    let response = reqwest::get(rpc_url(addr, &format!("/api/item/thumbnail?id={id}")))
        .await
        .expect("thumbnail");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "content-type"), "image/jpeg");
}

/// The desktop's Eagle sync allocates item ids from the same table the daemon's upload does.
/// An upload that read `MAX(id) + 1` outside the write lock and then upserted replaced whichever
/// sync item took that id in between (its tags, folders and favourite with it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uploads_racing_another_writer_never_overwrite_its_items() {
    use phoenix_db::PhoenixDb;
    use phoenix_db::items::insert_item_allocating_id;

    let data = tempfile::tempdir().expect("data dir");
    let db_path = data.path().join("suzaku.db");
    let state = DaemonState::open(&db_path)
        .expect("open state")
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state.clone()).await;

    const EACH: u32 = 40;
    let racer_path = db_path.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let racer_stop = std::sync::Arc::clone(&stop);
    let racer = std::thread::spawn(move || {
        let mut db = PhoenixDb::open(&racer_path).expect("second connection");
        let mut n = 0u32;
        // Keeps inserting for as long as the uploads run, so an id read by an upload is taken
        // by this writer almost every time before the upload inserts.
        while !racer_stop.load(std::sync::atomic::Ordering::Acquire) {
            let mut item = Item {
                id: ItemId(0),
                eagle_id: EagleId(format!("SYNCED{n:07}")),
                name: format!("synced {n}"),
                ext: "jpg".into(),
                kind: MediaKind::Image,
                size_bytes: 1,
                width: 1,
                height: 1,
                duration_ms: None,
                created_at_ms: 1,
                modified_at_ms: 1,
                rating: 0,
                content_rating: ContentRating::Unrated,
                favourite: true,
                seen: false,
                trashed_at_ms: None,
                url: None,
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: Vec::new(),
                tags: Vec::new(),
                palettes: Vec::new(),
                eagle_extra_json: None,
            };
            item.name = format!("synced {n}");
            insert_item_allocating_id(&mut db, &item).expect("sync-side insert");
            n += 1;
            std::thread::sleep(std::time::Duration::from_micros(300));
        }
        n
    });
    for n in 0..EACH {
        let png = png_bytes(8 + n, 8);
        let (status, body) = post_json(
            addr,
            "/api/item/upload",
            json!({
                "filename": format!("u{n}.png"),
                // Tags are written between reading the next id and inserting the item: they
                // widen the window the old code left open.
                "tags": [format!("t{n}a"), format!("t{n}b"), format!("t{n}c")],
                "dataBase64": base64::engine::general_purpose::STANDARD.encode(&png),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    stop.store(true, std::sync::atomic::Ordering::Release);
    let synced = racer.join().expect("racer");

    let db = state.db.lock().expect("lock db");
    let total: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        total,
        i64::from(EACH) + i64::from(synced),
        "no row replaced another"
    );
    let synced_intact: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM items WHERE eagle_id LIKE 'SYNCED%' AND favourite = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(synced_intact, i64::from(synced));
}

#[tokio::test]
async fn upload_deduplicates_by_blake3_hash() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state.clone()).await;
    let png = png_bytes(16, 16);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);

    let (_, first) = post_json(
        addr,
        "/api/item/upload",
        json!({ "filename": "a.png", "dataBase64": encoded }),
    )
    .await;
    assert_eq!(first["data"]["duplicate"], json!(false));
    let (status, second) = post_json(
        addr,
        "/api/item/upload",
        json!({ "filename": "renamed.png", "dataBase64": encoded }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["data"]["duplicate"], json!(true));
    assert_eq!(second["data"]["id"], first["data"]["id"]);
    assert_eq!(second["data"]["name"], json!("a"));

    let (_, listed) = get_json(addr, "/api/item/list").await;
    assert_eq!(listed["data"].as_array().expect("list").len(), 1);
    assert_eq!(
        fs::read_dir(data.path().join("uploads"))
            .expect("uploads")
            .count(),
        1
    );
    let hash: Vec<u8> = state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row("SELECT blake3_hash FROM items", [], |row| row.get(0))
        .expect("hash");
    assert_eq!(hash, phoenix_media::hash::blake3_bytes(&png).to_vec());

    // A different file is a new item.
    let other = base64_png(17, 17);
    let (_, third) = post_json(
        addr,
        "/api/item/upload",
        json!({ "filename": "b.png", "dataBase64": other }),
    )
    .await;
    assert_eq!(third["data"]["duplicate"], json!(false));
    assert_ne!(third["data"]["id"], first["data"]["id"]);
}

fn base64_png(width: u32, height: u32) -> String {
    base64::engine::general_purpose::STANDARD.encode(png_bytes(width, height))
}

#[tokio::test]
async fn upload_accepts_bodies_over_the_default_limit_and_rejects_bad_input() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state).await;

    // 13 MB of data is ~17.3 MB of base64 JSON: over the 16 MiB RPC cap, under the 64 MiB one.
    let big = vec![7u8; 13 * 1000 * 1000];
    let (status, body) = post_json(
        addr,
        "/api/item/upload",
        json!({
            "filename": "movie.mkv",
            "dataBase64": base64::engine::general_purpose::STANDARD.encode(&big),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["kind"], json!("video"));
    assert_eq!(body["data"]["size"], json!(big.len()));

    for bad in [
        json!({ "filename": "x.png", "dataBase64": "!!!not base64!!!" }),
        json!({ "filename": "x.png" }),
        json!({ "dataBase64": "AAAA" }),
        json!({ "filename": "..", "dataBase64": "AAAA" }),
        json!({ "filename": "x.png", "dataBase64": "" }),
        json!({ "filename": "x.png", "dataBase64": "AAAA", "folderId": "missing" }),
    ] {
        let (status, _) = post_json(addr, "/api/item/upload", bad.clone()).await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
            "{bad}: {status}"
        );
    }
}

#[test]
fn filenames_are_reduced_to_a_safe_component() {
    use crate::api::sanitize_filename;
    assert_eq!(
        sanitize_filename("../../etc/passwd").as_deref(),
        Some("passwd")
    );
    assert_eq!(
        sanitize_filename("C:\\temp\\pic.jpg").as_deref(),
        Some("pic.jpg")
    );
    assert_eq!(
        sanitize_filename("a<b>c?.png").as_deref(),
        Some("a_b_c_.png")
    );
    assert_eq!(sanitize_filename("..").as_deref(), None);
    assert_eq!(sanitize_filename("   ").as_deref(), None);
    assert!(sanitize_filename(&"é".repeat(400)).expect("name").len() <= 180);
    // The same rules as the desktop import: Windows device names and trailing dots.
    assert_eq!(sanitize_filename("CON.png").as_deref(), Some("_CON.png"));
    assert_eq!(sanitize_filename("lpt1").as_deref(), Some("_lpt1"));
    assert_eq!(sanitize_filename("pic.png. .").as_deref(), Some("pic.png"));
}

#[tokio::test]
async fn uploads_never_store_windows_device_names_or_trailing_dots() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state.clone()).await;
    let upload = |filename: String, png: Vec<u8>| async move {
        let (status, body) = post_json(
            addr,
            "/api/item/upload",
            json!({
                "filename": filename,
                "mimeType": "image/png",
                "dataBase64": base64::engine::general_purpose::STANDARD.encode(&png),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"].clone()
    };
    let stored = |item: &Value| -> Vec<String> {
        let id = item["id"].as_str().expect("id");
        let mut names: Vec<String> =
            fs::read_dir(data.path().join("uploads").join(format!("{id}.info")))
                .expect("info dir")
                .map(|entry| {
                    entry
                        .expect("entry")
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .filter(|name| !name.contains("_thumbnail."))
                .collect();
        names.sort();
        names
    };

    let device = upload("CON.png".to_string(), png_bytes(16, 16)).await;
    assert_eq!(device["name"], json!("_CON"));
    assert_eq!(stored(&device), ["_CON.png"]);

    // 183 bytes: the 180-byte cut lands right after the dot, which is trimmed, so the type
    // comes from the MIME type instead of leaving `aaa….` with a dangling dot.
    let long = upload(format!("{}.png", "a".repeat(179)), png_bytes(17, 16)).await;
    assert_eq!(long["name"], json!("a".repeat(179)));
    assert_eq!(long["ext"], json!("png"));
    assert_eq!(stored(&long), [format!("{}.png", "a".repeat(179))]);
}

// ---------------------------------------------------------------------------------------------
// Assistant
// ---------------------------------------------------------------------------------------------

async fn chat(addr: SocketAddr, message: &str, item_ids: &[&str]) -> Value {
    let (status, body) = post_json(
        addr,
        "/api/assistant/chat",
        json!({ "message": message, "itemIds": item_ids }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{message}: {body}");
    assert_eq!(body["status"], json!("success"));
    body["data"].clone()
}

#[tokio::test]
async fn assistant_answers_library_questions() {
    let state = tree_state();
    sql(
        &state,
        "UPDATE items SET blake3_hash = x'aa' WHERE id IN (1, 4);
         UPDATE items SET rating = 5, size_bytes = 50 WHERE id = 1;",
    );
    let addr = spawn_daemon_with(state).await;

    let stats = chat(addr, "give me a summary of my library", &[]).await;
    assert_eq!(stats["intent"], json!("stats"));
    assert_eq!(stats["stats"]["totalItems"], json!(4));
    assert_eq!(stats["stats"]["videos"], json!(1));
    assert_eq!(stats["stats"]["favourites"], json!(1));
    assert_eq!(stats["stats"]["folders"], json!(4));
    assert!(stats["reply"].as_str().expect("reply").contains("4 items"));

    let untagged = chat(addr, "find untagged items", &[]).await;
    assert_eq!(untagged["intent"], json!("untagged"));
    assert_eq!(untagged["total"], json!(2));
    let mut ids = ids_of(&untagged["items"]);
    ids.sort();
    assert_eq!(ids, ["ITEMOTHER", "ITEMROOT"]);
    assert_eq!(untagged["itemIds"].as_array().expect("ids").len(), 2);

    let unseen = chat(addr, "show unseen videos", &[]).await;
    assert_eq!(ids_of(&unseen["items"]), ["ITEMGRAND"]);

    let top = chat(addr, "top rated pictures", &[]).await;
    assert_eq!(top["intent"], json!("top_rated"));
    assert_eq!(ids_of(&top["items"]), ["ITEMCHILD", "ITEMROOT"]);

    let large = chat(addr, "what are my largest videos", &[]).await;
    assert_eq!(large["intent"], json!("large_videos"));
    assert_eq!(ids_of(&large["items"]), ["ITEMGRAND"]);

    let dupes = chat(addr, "find duplicates", &[]).await;
    assert_eq!(dupes["intent"], json!("duplicates"));
    assert_eq!(dupes["stats"]["groupCount"], json!(1));
    assert_eq!(dupes["total"], json!(2));

    let folders = chat(addr, "folder breakdown", &[]).await;
    assert_eq!(folders["intent"], json!("folder_breakdown"));
    assert_eq!(folders["stats"]["folders"][0]["name"], json!("Root"));
    assert_eq!(
        folders["stats"]["folders"][0]["recursiveItemCount"],
        json!(3)
    );

    let search = chat(addr, "find \"grand\"", &[]).await;
    assert_eq!(ids_of(&search["items"]), ["ITEMGRAND"]);

    let help = chat(addr, "hello there", &[]).await;
    assert_eq!(help["intent"], json!("help"));

    let (status, _) = post_json(addr, "/api/assistant/chat", json!({ "message": "  " })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

async fn apply(addr: SocketAddr, proposal_id: &str) -> (StatusCode, Value) {
    post_json(
        addr,
        "/api/changeset/apply",
        json!({ "proposalId": proposal_id }),
    )
    .await
}

#[tokio::test]
async fn assistant_tag_proposal_applies_and_undoes() {
    let state = tree_state();
    let addr = spawn_daemon_with(state.clone()).await;

    let reply = chat(addr, "tag untagged images as \"to sort\"", &[]).await;
    assert_eq!(reply["intent"], json!("proposal"));
    let proposal = &reply["proposal"];
    assert_eq!(proposal["kind"], json!("tag"));
    assert_eq!(proposal["destructive"], json!(false));
    assert_eq!(proposal["itemCount"], json!(2));
    let mut proposed = ids_of(&json!(
        proposal["itemIds"]
            .as_array()
            .expect("ids")
            .iter()
            .map(|id| json!({"id": id}))
            .collect::<Vec<_>>()
    ));
    proposed.sort();
    assert_eq!(proposed, ["ITEMOTHER", "ITEMROOT"]);
    assert!(
        proposal["summary"]
            .as_str()
            .expect("summary")
            .contains("to sort")
    );

    // Chat alone changed nothing.
    let (_, tagged) = get_json(addr, "/api/item/list?tags=to%20sort").await;
    assert!(tagged["data"].as_array().expect("list").is_empty());
    let epoch_before = state.current_epoch();

    let proposal_id = proposal["id"].as_str().expect("proposal id").to_string();
    let (status, applied) = apply(addr, &proposal_id).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let data = &applied["data"];
    assert_eq!(data["proposalId"], json!(proposal_id));
    assert_eq!(data["appliedOps"], json!(2));
    let change_set_id = data["changeSetId"].as_u64().expect("change set id");
    assert!(change_set_id < (1 << 53));
    assert!(state.current_epoch() > epoch_before);

    let (_, tagged) = get_json(addr, "/api/item/list?tags=to%20sort").await;
    let mut ids = ids_of(&tagged["data"]);
    ids.sort();
    assert_eq!(ids, ["ITEMOTHER", "ITEMROOT"]);

    // A proposal is single-use.
    let (status, _) = apply(addr, &proposal_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, undone) = post_json(
        addr,
        "/api/changeset/undo",
        json!({ "changeSetId": change_set_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone}");
    assert_eq!(undone["data"]["undoneOps"], json!(2));
    let (_, tagged) = get_json(addr, "/api/item/list?tags=to%20sort").await;
    assert!(tagged["data"].as_array().expect("list").is_empty());

    let (status, _) = post_json(
        addr,
        "/api/changeset/undo",
        json!({ "changeSetId": "nope" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post_json(addr, "/api/changeset/undo", json!({ "changeSetId": 1 })).await;
    assert!(status.is_client_error() || status.is_server_error());
}

#[tokio::test]
async fn assistant_rate_favourite_and_move_use_the_selection() {
    let state = tree_state();
    let addr = spawn_daemon_with(state.clone()).await;

    let rate = chat(addr, "rate these 4 stars", &["ITEMROOT", "2"]).await;
    assert_eq!(rate["proposal"]["kind"], json!("rate"));
    assert_eq!(rate["proposal"]["itemCount"], json!(2));
    let (status, applied) = apply(addr, rate["proposal"]["id"].as_str().expect("id")).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let (_, info) = get_json(addr, "/api/item/info?id=ITEMROOT").await;
    assert_eq!(info["data"]["star"], json!(4));
    let (_, info) = get_json(addr, "/api/item/info?id=ITEMCHILD").await;
    assert_eq!(info["data"]["star"], json!(4));

    // Items that already match are left out; if none would change, no proposal is made.
    let again = chat(addr, "rate these 4 stars", &["ITEMROOT", "ITEMCHILD"]).await;
    assert_eq!(again["intent"], json!("no_change"));
    assert!(again.get("proposal").is_none());

    let fav = chat(addr, "favourite unseen videos", &[]).await;
    assert_eq!(fav["proposal"]["kind"], json!("favourite"));
    assert_eq!(fav["proposal"]["itemIds"], json!(["ITEMGRAND"]));
    let (status, _) = apply(addr, fav["proposal"]["id"].as_str().expect("id")).await;
    assert_eq!(status, StatusCode::OK);
    let (_, favourites) = get_json(addr, "/api/item/list?favourite=true").await;
    assert_eq!(favourites["data"].as_array().expect("list").len(), 2);

    let unfav = chat(addr, "unfavourite these", &["ITEMGRAND"]).await;
    assert_eq!(unfav["proposal"]["kind"], json!("unfavourite"));

    let moved = chat(addr, "move untagged images to folder Other", &[]).await;
    assert_eq!(moved["proposal"]["kind"], json!("move"));
    assert_eq!(moved["proposal"]["itemIds"], json!(["ITEMROOT"]));
    let (status, applied) = apply(addr, moved["proposal"]["id"].as_str().expect("id")).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let (_, other) = get_json(addr, "/api/item/list?folders=OTHER").await;
    let mut ids = ids_of(&other["data"]);
    ids.sort();
    assert_eq!(ids, ["ITEMOTHER", "ITEMROOT"]);

    let missing = post_json(
        addr,
        "/api/assistant/chat",
        json!({ "message": "move these to folder Nowhere", "itemIds": ["ITEMROOT"] }),
    )
    .await;
    assert_eq!(missing.0, StatusCode::BAD_REQUEST);

    let no_selection = chat(addr, "tag them as x", &[]).await;
    assert_eq!(no_selection["intent"], json!("needs_selection"));
}

#[tokio::test]
async fn assistant_apply_moves_out_of_the_source_folder_and_reuses_an_existing_tag() {
    let state = tree_state();
    let addr = spawn_daemon_with(state.clone()).await;
    // ITEMROOT also sits in Child, so the move takes two items out of Child.
    sql(
        &state,
        "INSERT INTO item_folders (item_id, folder_id) VALUES (1, 2);",
    );

    let moved = chat(addr, "move items in folder Child to folder Other", &[]).await;
    assert_eq!(moved["proposal"]["kind"], json!("move"), "{moved}");
    let mut proposed = moved["proposal"]["itemIds"]
        .as_array()
        .expect("ids")
        .iter()
        .map(|id| id.as_str().expect("id").to_string())
        .collect::<Vec<_>>();
    proposed.sort();
    let (status, applied) = apply(addr, moved["proposal"]["id"].as_str().expect("id")).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let (_, other) = get_json(addr, "/api/item/list?folders=OTHER").await;
    let in_other = ids_of(&other["data"]);
    for id in &proposed {
        assert!(in_other.contains(id), "{id} moved into Other: {in_other:?}");
    }
    // Every proposed item directly in Child left it; one that was not stays where it was.
    let direct: Vec<(i64, i64)> = {
        let db = state.db.lock().expect("db");
        let mut stmt = db
            .conn()
            .prepare("SELECT item_id, folder_id FROM item_folders ORDER BY item_id, folder_id")
            .expect("prepare");
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .map(|row| row.expect("row"))
            .collect()
    };
    assert!(
        !direct.contains(&(1, 2)) && !direct.contains(&(2, 2)),
        "{direct:?}"
    );
    assert!(
        direct.contains(&(1, 1)),
        "the root folder link is untouched: {direct:?}"
    );
    if proposed.iter().any(|id| id == "ITEMGRAND") {
        assert!(
            direct.contains(&(3, 3)),
            "Grand was not the source: {direct:?}"
        );
    }
    let undo_ops = applied["data"]["appliedOps"].as_u64().expect("ops");
    assert!(
        undo_ops >= 4,
        "two adds and two removals at least: {applied}"
    );

    // A tag that already exists is reused, not created again.
    let tags_before: i64 = {
        let db = state.db.lock().expect("db");
        db.conn()
            .query_row("SELECT COUNT(*) FROM tags", [], |row| row.get(0))
            .expect("count")
    };
    let tag = chat(addr, "tag these as cat", &["ITEMROOT", "ITEMCHILD"]).await;
    assert_eq!(tag["proposal"]["itemIds"], json!(["ITEMROOT"]), "{tag}");
    let (status, applied) = apply(addr, tag["proposal"]["id"].as_str().expect("id")).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["appliedOps"], json!(1));
    let (_, cats) = get_json(addr, "/api/item/list?tags=cat").await;
    let mut cats = ids_of(&cats["data"]);
    cats.sort();
    assert_eq!(cats, ["ITEMCHILD", "ITEMGRAND", "ITEMROOT"]);
    let tags_after: i64 = {
        let db = state.db.lock().expect("db");
        db.conn()
            .query_row("SELECT COUNT(*) FROM tags", [], |row| row.get(0))
            .expect("count")
    };
    assert_eq!(tags_after, tags_before);
}

#[test]
fn assistant_chat_reads_from_the_pool_while_the_writer_is_held() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("library.db");
    drop(DaemonState::open_lazy(&db_path).expect("create db"));
    let state = DaemonState::open_lazy(&db_path).expect("open state");
    assert!(
        state.reader_count() > 0,
        "file-backed state has a reader pool"
    );
    seed_tree(&state);
    sql(
        &state,
        "UPDATE items SET blake3_hash = x'aa' WHERE id IN (1, 4);
         UPDATE items SET trashed_at_ms = 1 WHERE id = 3;",
    );

    // Chat must answer while another request holds the writer mutex.
    let writer = state.db.lock().expect("hold writer");
    let (sender, receiver) = std::sync::mpsc::channel();
    let worker = state.clone();
    std::thread::spawn(move || {
        let context = json!(["ITEMROOT", "2", "ITEMROOT", "nope", "99", " "]);
        let answers: Vec<Value> = [
            "give me stats",
            "find duplicates",
            "rate these 3 stars",
            "tag these as cat",
        ]
        .iter()
        .map(|message| {
            crate::assistant::chat_impl(&worker, &json!({ "message": message, "itemIds": context }))
                .expect("chat answer")
        })
        .collect();
        let _ = sender.send(answers);
    });
    let answers = receiver
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("chat answered without the writer lock");
    drop(writer);

    let stats = &answers[0]["stats"];
    assert_eq!(stats["totalItems"], json!(3));
    assert_eq!(stats["trashed"], json!(1));
    assert_eq!(stats["videos"], json!(0));
    assert_eq!(stats["untagged"], json!(2));
    assert_eq!(stats["unrated"], json!(2));
    assert_eq!(stats["unseen"], json!(2));
    assert_eq!(stats["favourites"], json!(1));
    assert_eq!(stats["folders"], json!(4));
    assert_eq!(stats["tags"], json!(2));
    assert_eq!(stats["totalBytes"], json!(3 * 1234));

    assert_eq!(
        answers[1]["stats"]["groups"],
        json!([["ITEMROOT", "ITEMOTHER"]])
    );
    assert_eq!(answers[1]["itemIds"], json!(["ITEMROOT", "ITEMOTHER"]));

    // Context ids resolve in order, deduplicated, with unknown ids dropped.
    assert_eq!(
        answers[2]["proposal"]["itemIds"],
        json!(["ITEMROOT", "ITEMCHILD"])
    );
    // ITEMCHILD already carries the confirmed tag.
    assert_eq!(answers[3]["proposal"]["itemIds"], json!(["ITEMROOT"]));
}

#[tokio::test]
async fn assistant_stats_on_an_empty_library_are_zero() {
    let addr = spawn_daemon().await;
    let stats = chat(addr, "stats", &[]).await;
    for key in [
        "totalItems",
        "images",
        "untagged",
        "trashed",
        "folders",
        "tags",
        "totalBytes",
    ] {
        assert_eq!(stats["stats"][key], json!(0), "{key}");
    }
}

#[test]
fn resolve_item_ids_prefers_external_ids_and_keeps_input_order() {
    let state = tree_state();
    sql(&state, "UPDATE items SET eagle_id = '3' WHERE id = 4;");
    let db = state.db.lock().expect("lock db");
    let raws: Vec<String> = ["3", " 2 ", "ITEMROOT", "2", "nope", "", "99", "ITEMGRAND"]
        .iter()
        .map(|raw| raw.to_string())
        .collect();
    assert_eq!(
        crate::api::resolve_item_ids(&db, &raws).expect("resolve"),
        [4, 2, 1, 3]
    );
}

#[test]
fn proposal_store_is_bounded_and_single_use() {
    use crate::assistant::{Proposal, ProposalAction, ProposalStore};
    let mut store = ProposalStore::default();
    let make = |id: String| Proposal::for_test(id, ProposalAction::Rate { stars: 1 });
    for n in 0..40 {
        store.insert(make(format!("p{n}")));
    }
    assert_eq!(store.len(), 32);
    assert!(store.take("p0").is_none(), "oldest proposals are evicted");
    assert!(store.take("p39").is_some());
    assert!(store.take("p39").is_none(), "a proposal can be taken once");
}

// ---------------------------------------------------------------------------------------------
// Pairing and LAN guard
// ---------------------------------------------------------------------------------------------

fn lan_router(state: DaemonState, control: Option<std::sync::Arc<ServerControl>>) -> axum::Router {
    build_router_with_options(
        state,
        RouterOptions {
            bearer_token: Some("rpc-token".to_string()),
            extra_bearer_tokens: vec!["mobile-token".to_string()],
            allow_non_loopback_host: true,
            server: control,
            listen_addr: Some(SocketAddr::from(([0, 0, 0, 0], 47120))),
            ..RouterOptions::default()
        },
    )
}

async fn get_with_token(addr: SocketAddr, path: &str, token: Option<&str>) -> StatusCode {
    let mut request = reqwest::Client::new().get(rpc_url(addr, path));
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    request.send().await.expect("request").status()
}

#[tokio::test]
async fn lan_mode_requires_a_token_on_every_api_route() {
    let _serial = UPLOADS.lock().await;
    let state = DaemonState::open_in_memory().expect("open state");
    seed_item(&state, 1, "EAGLE0000001", "one", "jpg", &[], &[]);
    let addr = spawn_router(lan_router(state, None)).await;
    for path in [
        "/api/item/list",
        "/api/folder/list",
        "/api/item/info?id=1",
        "/api/item/original?id=1",
        "/api/sync/delta",
        "/api/application/info",
        "/api/server/pairing",
    ] {
        assert_eq!(
            get_with_token(addr, path, None).await,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        assert_eq!(
            get_with_token(addr, path, Some("wrong")).await,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        assert_ne!(
            get_with_token(addr, path, Some("mobile-token")).await,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        assert_ne!(
            get_with_token(addr, path, Some("rpc-token")).await,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
    for path in [
        "/api/assistant/chat",
        "/api/changeset/apply",
        "/api/item/update",
        "/api/item/upload",
        "/api/item/update-matching",
        "/api/item/upload/stream",
        "/rpc",
        "/rpc/bin",
        "/mcp",
    ] {
        let response = reqwest::Client::new()
            .post(rpc_url(addr, path))
            .send()
            .await
            .expect("post");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    assert_eq!(get_with_token(addr, "/health", None).await, StatusCode::OK);
}

/// Sends a `Ping` envelope to `/rpc` (JSON) or `/rpc/bin` (postcard) on `addr`.
async fn post_rpc_ping(
    addr: SocketAddr,
    path: &str,
    token: Option<&str>,
    host: Option<&str>,
) -> reqwest::Response {
    use phoenix_protocol::{RpcEnvelope, RpcRequest};
    let envelope = RpcEnvelope {
        request_id: 7,
        payload: RpcRequest::Ping,
    };
    let mut request = reqwest::Client::new().post(rpc_url(addr, path));
    request = if path == "/rpc/bin" {
        request
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(postcard::to_allocvec(&envelope).expect("encode ping"))
    } else {
        request.json(&envelope)
    };
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    if let Some(host) = host {
        request = request.header(header::HOST, host);
    }
    request.send().await.expect("rpc request")
}

#[tokio::test]
async fn lan_mode_restricts_rpc_to_the_local_desktop() {
    use phoenix_protocol::{RpcEnvelope, RpcResponse};
    let state = DaemonState::open_in_memory().expect("open state");
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    for path in ["/rpc", "/rpc/bin"] {
        // A paired phone's token never reaches the RPC handlers: refused even from a loopback
        // peer, and a LAN `Host` is refused before the token is looked at.
        assert_eq!(
            post_rpc_ping(addr, path, Some("mobile-token"), None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        assert_eq!(
            post_rpc_ping(addr, path, Some("mobile-token"), Some("192.168.1.5:47120"))
                .await
                .status(),
            StatusCode::FORBIDDEN,
            "{path}"
        );
        assert_eq!(
            post_rpc_ping(addr, path, None, None).await.status(),
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        assert_eq!(
            post_rpc_ping(addr, path, Some("wrong"), None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        // The primary token from this computer still works (the desktop app and the CLI).
        let response = post_rpc_ping(addr, path, Some("rpc-token"), None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let decoded: RpcEnvelope<RpcResponse> = if path == "/rpc/bin" {
            postcard::from_bytes(&response.bytes().await.expect("body")).expect("decode")
        } else {
            response.json().await.expect("decode")
        };
        assert_eq!(decoded.request_id, 7, "{path}");
        assert!(
            matches!(decoded.payload, RpcResponse::Pong { .. }),
            "{path}"
        );
        let response = post_rpc_ping(addr, path, Some("rpc-token"), Some("localhost:47120")).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        // Even the primary token is refused under a LAN `Host` (or a DNS-rebinding name).
        for host in ["192.168.1.5:47120", "evil.example"] {
            assert_eq!(
                post_rpc_ping(addr, path, Some("rpc-token"), Some(host))
                    .await
                    .status(),
                StatusCode::FORBIDDEN,
                "{path} {host}"
            );
        }
    }

    // A LAN peer that spoofs a loopback `Host` and holds the primary token is stopped by the peer
    // check alone; the same request from an injected loopback peer proves the peer is the cause.
    let with_peer = |peer: SocketAddr, state: DaemonState| async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let router =
            lan_router(state, None).layer(axum::Extension(axum::extract::ConnectInfo(peer)));
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
        addr
    };
    let lan_peer = with_peer(SocketAddr::from(([192, 168, 1, 5], 5000)), state.clone()).await;
    let local_peer = with_peer(SocketAddr::from(([127, 0, 0, 1], 5000)), state.clone()).await;
    for path in ["/rpc", "/rpc/bin"] {
        for host in [None, Some("127.0.0.1:47120"), Some("localhost")] {
            assert_eq!(
                post_rpc_ping(lan_peer, path, Some("rpc-token"), host)
                    .await
                    .status(),
                StatusCode::FORBIDDEN,
                "{path} {host:?}"
            );
            assert_eq!(
                post_rpc_ping(lan_peer, path, Some("mobile-token"), host)
                    .await
                    .status(),
                StatusCode::FORBIDDEN,
                "{path} {host:?}"
            );
            assert_eq!(
                post_rpc_ping(local_peer, path, Some("rpc-token"), host)
                    .await
                    .status(),
                StatusCode::OK,
                "{path} {host:?}"
            );
        }
    }
    // The library API stays open to the phone from the same LAN peer.
    assert_eq!(
        get_with_token(lan_peer, "/api/library/info", Some("mobile-token")).await,
        StatusCode::OK
    );

    // Without connect info the peer is unknown, so LAN mode fails closed even for the primary
    // token.
    let plain = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let router = lan_router(state, None);
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
        addr
    };
    for path in ["/rpc", "/rpc/bin"] {
        assert_eq!(
            post_rpc_ping(plain, path, Some("rpc-token"), None)
                .await
                .status(),
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
}

#[tokio::test]
async fn loopback_mode_keeps_api_open_and_rpc_authenticated() {
    let state = DaemonState::open_in_memory().expect("open state");
    let router = crate::http::build_router_with_policy(state, Some("rpc-token".to_string()), false);
    let addr = spawn_router(router).await;
    assert_eq!(
        get_with_token(addr, "/api/item/list", None).await,
        StatusCode::OK
    );
    let response = reqwest::Client::new()
        .post(rpc_url(addr, "/rpc"))
        .send()
        .await
        .expect("post");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    // The mobile token is not accepted outside LAN mode.
    let router = build_router_with_options(
        DaemonState::open_in_memory().expect("state"),
        RouterOptions {
            bearer_token: Some("rpc-token".to_string()),
            extra_bearer_tokens: vec!["mobile-token".to_string()],
            ..RouterOptions::default()
        },
    );
    let addr = spawn_router(router).await;
    let response = reqwest::Client::new()
        .post(rpc_url(addr, "/rpc"))
        .header("Authorization", "Bearer mobile-token")
        .send()
        .await
        .expect("post");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn pairing_is_loopback_only_and_returns_the_link() {
    let data = tempfile::tempdir().expect("data dir");
    let control =
        std::sync::Arc::new(ServerControl::new(data.path(), 47120, true).expect("control"));
    let token = control.mobile_token().to_string();
    let state = DaemonState::open_in_memory().expect("open state");
    let addr = spawn_router(lan_router(state.clone(), Some(control.clone()))).await;

    // A loopback peer alone is not enough: the pairing route also needs a bearer token.
    assert_eq!(
        get_with_token(addr, "/api/server/pairing", None).await,
        StatusCode::UNAUTHORIZED
    );
    let (status, body) = get_authed_json(addr, "/api/server/pairing", "rpc-token").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["lanEnabled"], json!(true));
    assert_eq!(data["tokenPresent"], json!(true));
    assert_eq!(data["listenAddr"], json!("0.0.0.0:47120"));
    let urls = data["urls"].as_array().expect("urls");
    match data["pairingUri"].as_str() {
        Some(uri) => {
            assert!(uri.starts_with("suzaku://pair?url=http://"), "{uri}");
            assert!(uri.contains(":47120&token="), "{uri}");
            assert!(uri.contains(&format!("token={token}&name=")), "{uri}");
            assert!(!urls.is_empty());
        }
        None => assert!(urls.is_empty(), "no address means no link"),
    }
    assert!(!body.to_string().contains("rpc-token"));

    // Cached tray status probe enforces the same auth/loopback rules and returns the pairing state.
    assert_eq!(
        get_with_token(addr, "/api/server/pairing?cached=1", None).await,
        StatusCode::UNAUTHORIZED
    );
    let (status, cached_body) =
        get_authed_json(addr, "/api/server/pairing?cached=1", "rpc-token").await;
    assert_eq!(status, StatusCode::OK, "{cached_body}");
    assert_eq!(cached_body["data"]["lanEnabled"], json!(true));
    assert_eq!(cached_body["data"]["tokenPresent"], json!(true));
    assert_eq!(cached_body["data"]["pairingUri"], data["pairingUri"]);

    // A rebinding page on the same machine carries a foreign Host header.
    let response = reqwest::Client::new()
        .get(rpc_url(addr, "/api/server/pairing"))
        .header("Host", "evil.example")
        .header("Authorization", "Bearer rpc-token")
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Without connect info the peer is unknown, so the route fails closed.
    let plain = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let router = lan_router(state, Some(control));
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
        addr
    };
    let (status, _) = get_authed_json(plain, "/api/server/pairing", "mobile-token").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn pairing_without_server_control_reports_no_token() {
    let addr = spawn_daemon().await;
    let (status, body) = get_json(addr, "/api/server/pairing").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["tokenPresent"], json!(false));
    assert_eq!(body["data"]["pairingUri"], json!(null));
    assert_eq!(body["data"]["pairedDevices"], json!([]));
}

#[tokio::test]
async fn paired_devices_track_mobile_clients_and_revoke_blocks_tokens() {
    let data = tempfile::tempdir().expect("data dir");
    let control =
        std::sync::Arc::new(ServerControl::new(data.path(), 47120, true).expect("control"));
    let token_a = control.mobile_token();
    let state = tree_state();
    let router = build_router_with_options(
        state,
        RouterOptions {
            bearer_token: Some("rpc-token".to_string()),
            extra_bearer_tokens: Vec::new(),
            allow_non_loopback_host: true,
            disable_browser_extensions: false,
            server: Some(control.clone()),
            listen_addr: Some(SocketAddr::from(([0, 0, 0, 0], 47120))),
        },
    );
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();

    // Initially empty.
    let (status, body) = get_authed_json(addr, "/api/server/devices", "rpc-token").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["devices"], json!([]));

    // Mobile device 1 (iPhone) authenticates with token A.
    let resp = client
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(&token_a)
        .header("User-Agent", "SuzakuMobile/1.0 (iPhone; iOS 18.2)")
        .header("X-Suzaku-Device-Name", "Studio iPhone")
        .send()
        .await
        .expect("mobile request 1");
    assert_eq!(resp.status(), StatusCode::OK);

    // Local rpc.token sees the paired device, with NO raw token leaked in JSON.
    let (status, body) = get_authed_json(addr, "/api/server/devices", "rpc-token").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains(&token_a));
    assert!(!body.to_string().contains("rpc-token"));
    let devices = body["data"]["devices"].as_array().expect("devices array");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["name"], json!("Studio iPhone"));
    assert_eq!(devices[0]["platform"], json!("ios"));
    let iphone_id = devices[0]["id"].as_str().expect("id").to_string();

    // Mobile tokens cannot list or revoke paired devices.
    assert_eq!(
        get_with_token(addr, "/api/server/devices", Some(&token_a)).await,
        StatusCode::UNAUTHORIZED
    );
    let (status, _) = post_json_with_token(
        addr,
        "/api/server/devices/revoke",
        &token_a,
        json!({ "id": iphone_id }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Fetching fresh pairing info promotes token A and issues a fresh token B for device 2.
    let (status, pair_body) = get_authed_json(addr, "/api/server/pairing", "rpc-token").await;
    assert_eq!(status, StatusCode::OK, "{pair_body}");
    assert_eq!(
        pair_body["data"]["pairedDevices"]
            .as_array()
            .expect("pairedDevices")
            .len(),
        1
    );
    let token_b = control.mobile_token();
    assert_ne!(token_b, token_a);

    // Mobile device 2 (Android) authenticates with token B.
    let resp = client
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(&token_b)
        .header("User-Agent", "okhttp/4.12.0 Android")
        .send()
        .await
        .expect("mobile request 2");
    assert_eq!(resp.status(), StatusCode::OK);

    // Both devices are listed.
    let (status, body) = get_authed_json(addr, "/api/server/devices", "rpc-token").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["devices"].as_array().expect("devices").len(),
        2
    );

    // Revoking iPhone removes it and immediately blocks token A while token B keeps working!
    let (status, revoke_body) = post_json_with_token(
        addr,
        "/api/server/devices/revoke",
        "rpc-token",
        json!({ "id": iphone_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoke_body}");
    assert_eq!(revoke_body["data"]["revoked"], json!(true));
    assert_eq!(
        revoke_body["data"]["devices"]
            .as_array()
            .expect("remaining")
            .len(),
        1
    );
    assert!(!revoke_body.to_string().contains(&token_a));
    assert!(!revoke_body.to_string().contains(&token_b));

    let blocked = client
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(&token_a)
        .send()
        .await
        .expect("revoked request");
    assert_eq!(blocked.status(), StatusCode::UNAUTHORIZED);

    let still_ok = client
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(&token_b)
        .send()
        .await
        .expect("second device still active");
    assert_eq!(still_ok.status(), StatusCode::OK);

    // Revoking the second device rotates mobile.token and blocks token B too.
    let android_id = revoke_body["data"]["devices"][0]["id"]
        .as_str()
        .expect("android id")
        .to_string();
    let (status, revoke_body2) = post_json_with_token(
        addr,
        "/api/server/devices/revoke",
        "rpc-token",
        json!({ "id": android_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoke_body2}");
    assert_eq!(revoke_body2["data"]["tokenRotated"], json!(true));
    assert_eq!(revoke_body2["data"]["devices"], json!([]));

    let blocked_b = client
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(&token_b)
        .send()
        .await
        .expect("revoked request b");
    assert_eq!(blocked_b.status(), StatusCode::UNAUTHORIZED);

    // Unknown id returns 404.
    let (status, _) = post_json_with_token(
        addr,
        "/api/server/devices/revoke",
        "rpc-token",
        json!({ "id": "dev-does-not-exist" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn device_management_routes_reject_foreign_host_unknown_peer_and_extension_origin() {
    let data = tempfile::tempdir().expect("data dir");
    let control =
        std::sync::Arc::new(ServerControl::new(data.path(), 47120, true).expect("control"));
    let state = tree_state();
    let make_router = || {
        build_router_with_options(
            state.clone(),
            RouterOptions {
                bearer_token: Some("rpc-token".to_string()),
                extra_bearer_tokens: Vec::new(),
                allow_non_loopback_host: true,
                disable_browser_extensions: false,
                server: Some(control.clone()),
                listen_addr: Some(SocketAddr::from(([0, 0, 0, 0], 47120))),
            },
        )
    };
    let addr = spawn_router(make_router()).await;
    let client = reqwest::Client::new();
    let ext_origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";

    // Non-loopback Host header is rejected with 403 even with valid rpc-token.
    let foreign_get = client
        .get(rpc_url(addr, "/api/server/devices"))
        .header("Host", "evil.example")
        .bearer_auth("rpc-token")
        .send()
        .await
        .expect("foreign host get");
    assert_eq!(foreign_get.status(), StatusCode::FORBIDDEN);

    let foreign_post = client
        .post(rpc_url(addr, "/api/server/devices/revoke"))
        .header("Host", "evil.example")
        .bearer_auth("rpc-token")
        .json(&json!({ "id": "dev-1" }))
        .send()
        .await
        .expect("foreign host post");
    assert_eq!(foreign_post.status(), StatusCode::FORBIDDEN);

    // Browser extension Origin is rejected with 403 even with valid rpc-token.
    let ext_get = client
        .get(rpc_url(addr, "/api/server/devices"))
        .header("Origin", ext_origin)
        .bearer_auth("rpc-token")
        .send()
        .await
        .expect("extension origin get");
    assert_eq!(ext_get.status(), StatusCode::FORBIDDEN);

    let ext_post = client
        .post(rpc_url(addr, "/api/server/devices/revoke"))
        .header("Origin", ext_origin)
        .bearer_auth("rpc-token")
        .json(&json!({ "id": "dev-1" }))
        .send()
        .await
        .expect("extension origin post");
    assert_eq!(ext_post.status(), StatusCode::FORBIDDEN);

    // Unknown/non-loopback peer (no ConnectInfo in LAN mode) fails closed with 403 even with rpc-token.
    let plain_addr = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let router = make_router();
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
        addr
    };
    let (status, _) = get_authed_json(plain_addr, "/api/server/devices", "rpc-token").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = post_json_with_token(
        plain_addr,
        "/api/server/devices/revoke",
        "rpc-token",
        json!({ "id": "dev-1" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn paired_devices_isolate_locked_folder_sessions_and_revoke_only_target_session() {
    use argon2::password_hash::{PasswordHasher as _, SaltString};

    let data = tempfile::tempdir().expect("data dir");
    let control =
        std::sync::Arc::new(ServerControl::new(data.path(), 47120, true).expect("control"));
    let token_a = control.mobile_token();

    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 2, None, "Vault", None);
    seed_item(
        &state,
        10,
        "VAULTITEM01",
        "secret",
        "png",
        &[],
        &[FolderId(2)],
    );
    let salt = SaltString::from_b64("c2FsdHlzYWx0eXNhbHQ").expect("salt");
    let params = argon2::Params::new(1024, 1, 1, None).expect("argon2 params");
    let phc = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password(b"vault-pass", &salt)
        .expect("hash password")
        .to_string();
    sql(
        &state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"{phc}\"}}' WHERE id = 2;"
        ),
    );

    let router = build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some("rpc-token".to_string()),
            extra_bearer_tokens: Vec::new(),
            allow_non_loopback_host: true,
            disable_browser_extensions: false,
            server: Some(control.clone()),
            listen_addr: Some(SocketAddr::from(([0, 0, 0, 0], 47120))),
        },
    );
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();

    // Pair Device A using token A, then open pairing to promote token A and obtain token B for Device B.
    let resp = client
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(&token_a)
        .header("X-Suzaku-Device-Name", "Studio iPhone")
        .send()
        .await
        .expect("pair device A");
    assert_eq!(resp.status(), StatusCode::OK);
    let (status, _) = get_authed_json(addr, "/api/server/pairing", "rpc-token").await;
    assert_eq!(status, StatusCode::OK);
    let token_b = control.mobile_token();
    assert_ne!(token_b, token_a);

    let resp = client
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(&token_b)
        .header("X-Suzaku-Device-Name", "Studio iPad")
        .send()
        .await
        .expect("pair device B");
    assert_eq!(resp.status(), StatusCode::OK);

    // Helper: fetch folder list's `isLocked` flag for folder 2 under a given bearer token.
    let vault_locked_for = |tok: &str| {
        let tok = tok.to_string();
        async move {
            let (st, body) = get_authed_json(addr, "/api/folder/list", &tok).await;
            assert_eq!(st, StatusCode::OK, "{body}");
            let folders = body["data"].as_array().expect("folders array");
            folders
                .iter()
                .find(|f| f["id"] == json!("2"))
                .expect("vault folder")
                .get("isLocked")
                .and_then(Value::as_bool)
                .expect("isLocked bool")
        }
    };

    // Initially locked for Device A, Device B, and Desktop.
    assert!(vault_locked_for(&token_a).await);
    assert!(vault_locked_for(&token_b).await);
    assert!(vault_locked_for("rpc-token").await);

    // Unlocking on Device A does NOT unlock the folder for Device B or Desktop.
    let (st, body) = post_json_with_token(
        addr,
        "/api/folder/unlock",
        &token_a,
        json!({ "id": "2", "password": "vault-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(!vault_locked_for(&token_a).await);
    assert!(
        vault_locked_for(&token_b).await,
        "Device A unlock must not unlock Device B"
    );
    assert!(
        vault_locked_for("rpc-token").await,
        "Device A unlock must not unlock Desktop"
    );

    // Unlock on Device B and Desktop too.
    for tok in [&token_b, "rpc-token"] {
        let (st, body) = post_json_with_token(
            addr,
            "/api/folder/unlock",
            tok,
            json!({ "id": "2", "password": "vault-pass" }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{tok}: {body}");
    }
    assert!(!vault_locked_for(&token_b).await);
    assert!(!vault_locked_for("rpc-token").await);

    // Revoke Device A: Device A's session is evicted and its token is rejected (401), while
    // Device B's and Desktop's unlocked sessions remain intact.
    let (_, devices_body) = get_authed_json(addr, "/api/server/devices", "rpc-token").await;
    let dev_a_id = devices_body["data"]["devices"]
        .as_array()
        .expect("devices")
        .iter()
        .find(|d| d["name"] == json!("Studio iPhone"))
        .expect("device A")
        .get("id")
        .and_then(Value::as_str)
        .expect("id")
        .to_string();
    let (st, body) = post_json_with_token(
        addr,
        "/api/server/devices/revoke",
        "rpc-token",
        json!({ "id": dev_a_id }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");

    let sid_a = DaemonState::session_id_for_token(&token_a);
    let snap = state
        .folder_lock_snapshot(&state.read_db().expect("read_db"))
        .expect("lock snapshot");
    assert!(
        !state
            .unlocked_folders_for_session(Some(sid_a), &snap.verifier_fingerprints)
            .contains(&FolderId(2)),
        "revoking Device A must evict its unlocked folder session"
    );
    assert_eq!(
        get_with_token(addr, "/api/folder/list", Some(&token_a)).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        !vault_locked_for(&token_b).await,
        "Device B's unlocked folder session must remain valid"
    );
    assert!(
        !vault_locked_for("rpc-token").await,
        "Desktop's unlocked folder session must remain valid"
    );
}

#[tokio::test]
async fn plugin_bridge_routes_are_gone() {
    let addr = spawn_daemon().await;
    for path in [
        "/api/plugins",
        "/plugins/demo/eagle-shim.js",
        "/plugins/demo/index.html",
    ] {
        let response = reqwest::get(rpc_url(addr, path)).await.expect("request");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

// ---------------------------------------------------------------------------------------------
// Delta after ChangeSets, and the lazy (production) state
// ---------------------------------------------------------------------------------------------

async fn delta_ids(addr: SocketAddr, since: i64) -> Vec<String> {
    let (_, page) = get_json(addr, &format!("/api/sync/delta?since={since}")).await;
    let mut ids = ids_of(&page["data"]["items"]);
    ids.sort();
    ids
}

async fn post_json_with_token(
    addr: SocketAddr,
    path: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .post(rpc_url(addr, path))
        .header("Authorization", format!("Bearer {token}"))
        .json(&body)
        .send()
        .await
        .expect("api post");
    let status = response.status();
    let body = response.json().await.expect("api json");
    (status, body)
}

fn change_set_state(state: &DaemonState, id: u64) -> String {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row(
            "SELECT state FROM change_sets WHERE id = ?1",
            [id as i64],
            |row| row.get(0),
        )
        .expect("change set state")
}

fn change_set_actor(state: &DaemonState, id: u64) -> String {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row(
            "SELECT actor FROM change_sets WHERE id = ?1",
            [id as i64],
            |row| row.get(0),
        )
        .expect("change set actor")
}

/// Chats a favourite proposal and applies it with `token`, answering the change-set id.
async fn apply_favourite_with_token(addr: SocketAddr, token: &str) -> u64 {
    let (status, reply) = post_json_with_token(
        addr,
        "/api/assistant/chat",
        token,
        json!({ "message": "favourite untagged images", "itemIds": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let proposal_id = reply["data"]["proposal"]["id"]
        .as_str()
        .expect("proposal id")
        .to_string();
    let (status, applied) = post_json_with_token(
        addr,
        "/api/changeset/apply",
        token,
        json!({ "proposalId": proposal_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    applied["data"]["changeSetId"]
        .as_u64()
        .expect("change set id")
}

#[tokio::test]
async fn assistant_undo_conflict_keeps_receipt_and_epoch_until_retry() {
    use axum::{Extension, Json, body::to_bytes, extract::State};
    use phoenix_core::{ChangeOp, ChangeSet, ChangeSetId, ChangeSetState};

    let state = tree_state();
    let id = ChangeSetId(8_901);
    state
        .apply_change_set(ChangeSet {
            id,
            summary: "fixture".into(),
            actor: crate::assistant::MOBILE_ASSISTANT_ACTOR.into(),
            created_at_ms: 100,
            state: ChangeSetState::Proposed,
            ops: vec![ChangeOp::SetFavourite {
                item_id: ItemId(1),
                favourite: true,
            }],
        })
        .unwrap();
    let call = |key: Value| {
        crate::assistant::undo(
            State(state.clone()),
            Extension(crate::api::Caller::default()),
            Json(json!({"changeSetId":key})),
        )
    };
    let epoch = state.current_epoch();
    sql(&state, "UPDATE items SET favourite=0 WHERE id=1");
    let conflict = call(json!(id.0.to_string())).await;
    assert_eq!(conflict.status(), StatusCode::BAD_REQUEST);
    let body: Value =
        serde_json::from_slice(&to_bytes(conflict.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["status"], "error");
    assert!(body["error"].as_str().unwrap().contains("newer edit"));
    assert_eq!(change_set_state(&state, id.0), "applied");
    assert_eq!(state.current_epoch(), epoch);
    sql(&state, "UPDATE items SET favourite=1 WHERE id=1");
    let retry = call(json!(id.0)).await;
    assert_eq!(retry.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(retry.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["data"]["changeSetId"], id.0);
    assert_eq!(body["data"]["undoneOps"], 1);
    assert_eq!(change_set_state(&state, id.0), "undone");
    assert_ne!(state.current_epoch(), epoch);
}

#[tokio::test]
async fn untrusted_undo_is_scoped_to_mobile_assistant_change_sets() {
    use phoenix_core::{ChangeOp, ChangeSet, ChangeSetId, ChangeSetState};

    let state = tree_state();
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Change sets written by the desktop, the CLI/MCP (`user`), the autotagger and the desktop
    // assistant: a paired phone must not be able to revert any of them.
    let foreign = [
        (9_001_u64, "user"),
        (9_002, "desktop"),
        (9_003, "autotag"),
        (9_004, "assistant"),
    ];
    for (id, actor) in foreign {
        state
            .apply_change_set(ChangeSet {
                id: ChangeSetId(id),
                summary: format!("{actor} edit"),
                actor: actor.into(),
                created_at_ms: 0,
                state: ChangeSetState::Proposed,
                ops: vec![ChangeOp::SetRating {
                    item_id: ItemId(1),
                    rating: 5,
                }],
            })
            .expect("apply foreign change set");
    }
    for (id, actor) in foreign {
        let (status, body) = post_json_with_token(
            addr,
            "/api/changeset/undo",
            "mobile-token",
            json!({ "changeSetId": id }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{actor}: {body}");
        // The numeric id as a string takes the same path.
        let (status, _) = post_json_with_token(
            addr,
            "/api/changeset/undo",
            "mobile-token",
            json!({ "changeSetId": id.to_string() }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{actor} (string id)");
        assert_eq!(change_set_state(&state, id), "applied", "{actor}");
    }
    let (_, info) = get_authed_json(addr, "/api/item/info?id=ITEMROOT", "mobile-token").await;
    assert_eq!(info["data"]["star"], json!(5), "nothing was reverted");

    // An unknown id stays a 404 for the phone.
    let (status, _) = post_json_with_token(
        addr,
        "/api/changeset/undo",
        "mobile-token",
        json!({ "changeSetId": 123_456 }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // What the phone applies carries the mobile actor and the phone can undo it.
    let mobile = apply_favourite_with_token(addr, "mobile-token").await;
    assert_eq!(change_set_actor(&state, mobile), "mobile-assistant");
    let (status, body) = post_json_with_token(
        addr,
        "/api/changeset/undo",
        "mobile-token",
        json!({ "changeSetId": mobile }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(change_set_state(&state, mobile), "undone");

    // A trusted local apply keeps the `assistant` actor, which the phone cannot undo.
    let trusted = apply_favourite_with_token(addr, "rpc-token").await;
    assert_eq!(change_set_actor(&state, trusted), "assistant");
    let (status, _) = post_json_with_token(
        addr,
        "/api/changeset/undo",
        "mobile-token",
        json!({ "changeSetId": trusted }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(change_set_state(&state, trusted), "applied");

    // The trusted local caller (per-run token from this computer) undoes any change set.
    for id in [trusted, 9_004, 9_001] {
        let (status, body) = post_json_with_token(
            addr,
            "/api/changeset/undo",
            "rpc-token",
            json!({ "changeSetId": id }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
        assert_eq!(change_set_state(&state, id), "undone");
    }
    let mobile_again = apply_favourite_with_token(addr, "mobile-token").await;
    let (status, _) = post_json_with_token(
        addr,
        "/api/changeset/undo",
        "rpc-token",
        json!({ "changeSetId": mobile_again }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Phone batch keys keep their own undo path (an unknown batch is a 404, not a 403).
    let (status, body) = post_json_with_token(
        addr,
        "/api/changeset/undo",
        "mobile-token",
        json!({ "changeSetId": "batch-unknown" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn change_set_apply_and_undo_show_up_in_the_delta_feed() {
    let state = tree_state();
    let addr = spawn_daemon_with(state).await;
    // Everything is older than "now"; the cursor starts after it.
    let cursor = crate::api::now_ms();
    assert!(delta_ids(addr, cursor).await.is_empty());

    let proposal = chat(addr, "favourite untagged images", &[]).await;
    let (status, applied) = apply(addr, proposal["proposal"]["id"].as_str().expect("id")).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(delta_ids(addr, cursor).await, ["ITEMOTHER", "ITEMROOT"]);

    let after_apply = crate::api::now_ms() + 1;
    std::thread::sleep(std::time::Duration::from_millis(5));
    let (status, _) = post_json(
        addr,
        "/api/changeset/undo",
        json!({ "changeSetId": applied["data"]["changeSetId"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        delta_ids(addr, after_apply).await,
        ["ITEMOTHER", "ITEMROOT"]
    );
}

#[tokio::test]
async fn lazy_state_serves_edits_without_building_the_index() {
    use phoenix_core::Query;
    use phoenix_protocol::{RpcRequest, RpcResponse};

    let data = tempfile::tempdir().expect("data dir");
    let db_path = data.path().join("phoenix.db");
    let state = DaemonState::open_lazy(&db_path)
        .expect("open lazy")
        .with_data_dir(data.path());
    seed_folder(&state, 1, Some("FOLDERAAAA"), "Inbox", None);
    seed_item(&state, 1, "EAGLE0000001", "one", "png", &[], &[]);
    seed_item(&state, 2, "EAGLE0000002", "two", "png", &["old"], &[]);
    assert!(!state.is_index_hydrated());
    let addr = spawn_daemon_with(state.clone()).await;

    let proposal = chat(addr, "tag untagged images as fresh", &[]).await;
    let (status, applied) = apply(addr, proposal["proposal"]["id"].as_str().expect("id")).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let (_, tagged) = get_json(addr, "/api/item/list?tags=fresh").await;
    assert_eq!(ids_of(&tagged["data"]), ["EAGLE0000001"]);

    let (status, _) = post_json(
        addr,
        "/api/changeset/undo",
        json!({ "changeSetId": applied["data"]["changeSetId"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, tagged) = get_json(addr, "/api/item/list?tags=fresh").await;
    assert!(tagged["data"].as_array().expect("list").is_empty());

    let (status, _) = post_json(
        addr,
        "/api/item/update",
        json!({ "id": "2", "favourite": true, "folders": ["FOLDERAAAA"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, uploaded) = post_json(
        addr,
        "/api/item/upload",
        json!({ "filename": "new.png", "dataBase64": base64_png(12, 12) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    assert!(
        !state.is_index_hydrated(),
        "API writes must not force an index build"
    );

    // The first index-backed request builds the index from the database, edits included.
    match state.handle_rpc(RpcRequest::OpenQuery {
        query: Query::default(),
    }) {
        RpcResponse::QueryOpened { total_count, .. } => assert_eq!(total_count, 3),
        other => panic!("expected QueryOpened, got {other:?}"),
    }
    assert!(state.is_index_hydrated());
}

#[tokio::test]
async fn upload_refuses_to_write_inside_the_adopted_library() {
    let library = tempfile::tempdir().expect("library");
    // `--db` / data dir placed inside the .library: uploads would land in Eagle's folder.
    let data = library.path().join("phoenix-data");
    fs::create_dir_all(&data).expect("data");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(&data);
    set_library_root(&state, library.path());
    let addr = spawn_daemon_with(state).await;
    let (status, body) = post_json(
        addr,
        "/api/item/upload",
        json!({ "filename": "a.png", "dataBase64": base64_png(8, 8) }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!data.join("uploads").exists());
    assert_eq!(listing(library.path()), ["phoenix-data"]);
}

// ---------------------------------------------------------------------------------------------
// Auth on loopback, inert file responses, delta after ChangeSets, lazy index
// ---------------------------------------------------------------------------------------------

async fn get_authed_json(addr: SocketAddr, path: &str, token: &str) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(rpc_url(addr, path))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("authed request");
    let status = response.status();
    let body = response.json().await.expect("authed json");
    (status, body)
}

fn loopback_router(
    state: DaemonState,
    control: Option<std::sync::Arc<ServerControl>>,
) -> axum::Router {
    build_router_with_options(
        state,
        RouterOptions {
            bearer_token: Some("rpc-token".to_string()),
            extra_bearer_tokens: vec!["mobile-token".to_string()],
            allow_non_loopback_host: false,
            server: control,
            listen_addr: Some(SocketAddr::from(([127, 0, 0, 1], 47120))),
            ..RouterOptions::default()
        },
    )
}

#[tokio::test]
async fn loopback_pairing_and_mutations_require_a_bearer_token() {
    let _serial = UPLOADS.lock().await;
    let data = tempfile::tempdir().expect("data dir");
    let control =
        std::sync::Arc::new(ServerControl::new(data.path(), 47120, false).expect("control"));
    let state = tree_state();
    let addr = spawn_router(loopback_router(state, Some(control))).await;

    // Unauthenticated loopback requests are refused on the secret and every mutating route.
    assert_eq!(
        get_with_token(addr, "/api/server/pairing", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_with_token(addr, "/api/server/pairing", Some("wrong")).await,
        StatusCode::UNAUTHORIZED
    );
    for path in [
        "/api/item/update",
        "/api/item/upload",
        "/api/item/update-matching",
        "/api/item/upload/stream",
        "/api/item/addFromURL",
        "/api/item/addFromURLs",
        "/api/item/addFromPath",
        "/api/item/addFromPaths",
        "/api/item/addBookmark",
        "/api/changeset/apply",
        "/api/changeset/undo",
        "/api/assistant/chat",
        "/api/item/comment/add",
        "/api/item/comment/update",
        "/api/item/comment/remove",
    ] {
        let (status, body) = post_json(addr, path, json!({ "id": "1", "favourite": true })).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        let response = reqwest::Client::new()
            .post(rpc_url(addr, path))
            .header("Authorization", "Bearer wrong")
            .json(&json!({}))
            .send()
            .await
            .expect("post");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    // Nothing was written.
    let (_, info) = get_json(addr, "/api/item/info?id=1").await;
    assert_eq!(info["data"]["isDeleted"], json!(false));
    assert_eq!(info["data"]["star"], json!(0));

    // Reads and `/health` stay open on loopback.
    assert_eq!(
        get_with_token(addr, "/api/item/list", None).await,
        StatusCode::OK
    );
    assert_eq!(get_with_token(addr, "/health", None).await, StatusCode::OK);

    // The per-run token works; the mobile token is not accepted outside LAN mode.
    let (status, body) = get_authed_json(addr, "/api/server/pairing", "rpc-token").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["lanEnabled"], json!(false));
    assert_eq!(
        body["data"]["pairingUri"],
        json!(null),
        "no link while LAN is off"
    );
    assert_eq!(
        get_with_token(addr, "/api/server/pairing", Some("mobile-token")).await,
        StatusCode::UNAUTHORIZED
    );
    let response = reqwest::Client::new()
        .post(rpc_url(addr, "/api/item/update"))
        .header("Authorization", "Bearer rpc-token")
        .json(&json!({ "id": "1", "star": 4 }))
        .send()
        .await
        .expect("post");
    assert_eq!(response.status(), StatusCode::OK);
    let (_, info) = get_json(addr, "/api/item/info?id=1").await;
    assert_eq!(info["data"]["star"], json!(4));
}

#[tokio::test]
async fn lan_mode_accepts_the_mobile_token_on_mutations_and_pairing() {
    let data = tempfile::tempdir().expect("data dir");
    let control =
        std::sync::Arc::new(ServerControl::new(data.path(), 47120, true).expect("control"));
    let addr = spawn_router(lan_router(tree_state(), Some(control))).await;
    for token in ["mobile-token", "rpc-token"] {
        let response = reqwest::Client::new()
            .post(rpc_url(addr, "/api/item/update"))
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "id": "1", "favourite": true }))
            .send()
            .await
            .expect("post");
        assert_eq!(response.status(), StatusCode::OK, "{token}");
        assert_eq!(
            get_with_token(addr, "/api/server/pairing", Some(token)).await,
            StatusCode::OK,
            "{token}"
        );
    }
}

fn assert_inert(response: &reqwest::Response, active: bool) {
    assert_eq!(header_text(response, "x-content-type-options"), "nosniff");
    assert_eq!(
        header_text(response, "content-security-policy"),
        "sandbox; default-src 'none'"
    );
    let disposition = header_text(response, "content-disposition");
    if active {
        assert_eq!(disposition, "attachment");
    } else {
        assert!(disposition.is_empty(), "{disposition}");
    }
}

#[tokio::test]
async fn active_web_originals_are_forced_downloads_with_hardening_headers() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let bodies: [(&str, &str, &[u8]); 6] = [
        (
            "svg",
            "EAGLESVG0001",
            b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'/>",
        ),
        (
            "html",
            "EAGLEHTM0001",
            b"<html><script>alert(1)</script></html>",
        ),
        ("js", "EAGLEJS00001", b"alert(1)"),
        (
            "xhtml",
            "EAGLEXHT0001",
            b"<html xmlns='http://www.w3.org/1999/xhtml'/>",
        ),
        ("css", "EAGLECSS0001", b"body{}"),
        ("xml", "EAGLEXML0001", b"<?xml version='1.0'?><a/>"),
    ];
    for (index, (ext, eagle_id, body)) in bodies.iter().enumerate() {
        let info = data.path().join("uploads").join(format!("{eagle_id}.info"));
        fs::create_dir_all(&info).expect("dir");
        fs::write(info.join(format!("doc.{ext}")), body).expect("file");
        seed_item(&state, index as u32 + 1, eagle_id, "doc", ext, &[], &[]);
    }
    let addr = spawn_daemon_with(state).await;

    for (_, eagle_id, body) in bodies {
        let url = rpc_url(addr, &format!("/api/item/original?id={eagle_id}"));
        let response = reqwest::get(&url).await.expect("request");
        assert_eq!(response.status(), StatusCode::OK, "{eagle_id}");
        assert_eq!(
            header_text(&response, "content-type"),
            "application/octet-stream",
            "{eagle_id}"
        );
        assert_inert(&response, true);
        let etag = header_text(&response, "etag");
        assert_eq!(response.bytes().await.expect("body").as_ref(), body);

        // 206 and 304 carry the same hardening.
        let partial = reqwest::Client::new()
            .get(&url)
            .header("Range", "bytes=0-1")
            .send()
            .await
            .expect("range");
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_inert(&partial, true);
        let cached = reqwest::Client::new()
            .get(&url)
            .header("If-None-Match", etag)
            .send()
            .await
            .expect("conditional");
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_inert(&cached, true);
        let unsatisfiable = reqwest::Client::new()
            .get(&url)
            .header("Range", "bytes=5000-")
            .send()
            .await
            .expect("range");
        assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_inert(&unsatisfiable, true);
    }
}

#[tokio::test]
async fn images_and_thumbnails_carry_hardening_headers_without_forced_download() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let info = data.path().join("uploads").join("EAGLEPNG0001.info");
    fs::create_dir_all(&info).expect("dir");
    fs::write(info.join("pic.png"), png_bytes(8, 8)).expect("png");
    fs::write(info.join("pic_thumbnail.png"), png_bytes(4, 4)).expect("thumbnail");
    seed_item(&state, 1, "EAGLEPNG0001", "pic", "png", &[], &[]);
    // A malicious "thumbnail" whose bytes are SVG: nosniff + sandbox keep it inert.
    let evil = data.path().join("uploads").join("EAGLEEVIL0001.info");
    fs::create_dir_all(&evil).expect("dir");
    fs::write(evil.join("evil.png"), b"<svg onload='alert(1)'/>").expect("evil");
    fs::write(
        evil.join("evil_thumbnail.png"),
        b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'/>",
    )
    .expect("evil thumbnail");
    seed_item(&state, 2, "EAGLEEVIL0001", "evil", "png", &[], &[]);
    let addr = spawn_daemon_with(state).await;

    for (path, mime) in [
        ("/api/item/original?id=EAGLEPNG0001", "image/png"),
        ("/api/item/thumbnail?id=EAGLEPNG0001", "image/png"),
        ("/api/item/thumbnail?id=EAGLEEVIL0001", "image/png"),
        ("/api/item/original?id=EAGLEEVIL0001", "image/png"),
    ] {
        let response = reqwest::get(rpc_url(addr, path)).await.expect("request");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(header_text(&response, "content-type"), mime, "{path}");
        assert_inert(&response, false);
    }
}

fn change_set_ops_state() -> (DaemonState, TagId) {
    let state = tree_state();
    let tag_id: i64 = state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row("SELECT id FROM tags WHERE name = 'cat'", [], |row| {
            row.get(0)
        })
        .expect("cat tag");
    (state, TagId(tag_id as u32))
}

#[tokio::test]
async fn rpc_change_sets_stamp_modified_time_for_tag_folder_rating_and_undo() {
    use phoenix_core::{ChangeOp, ChangeSet, ChangeSetId, ChangeSetState};
    use phoenix_protocol::{RpcRequest, RpcResponse};

    let (state, cat) = change_set_ops_state();
    let addr = spawn_daemon_with(state.clone()).await;
    let cursor = crate::api::now_ms();
    assert!(delta_ids(addr, cursor).await.is_empty());
    std::thread::sleep(std::time::Duration::from_millis(5));

    let provenance = Provenance {
        source: "test".to_string(),
        updated_at_ms: 1,
        confidence_bps: None,
    };
    let change_set = ChangeSet {
        id: ChangeSetId(4_242),
        summary: "tag, folder, rating".into(),
        actor: "test".into(),
        created_at_ms: 0,
        state: ChangeSetState::Proposed,
        ops: vec![
            ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: cat,
                suggested: false,
                provenance,
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(4),
                folder_id: FolderId(1),
            },
            ChangeOp::SetRating {
                item_id: ItemId(2),
                rating: 3,
            },
            ChangeOp::SetFavourite {
                item_id: ItemId(3),
                favourite: true,
            },
        ],
    };
    let state_for_rpc = state.clone();
    let applied = tokio::task::spawn_blocking(move || {
        state_for_rpc.handle_rpc(RpcRequest::ApplyChangeSet { change_set })
    })
    .await
    .expect("apply worker");
    assert!(
        matches!(applied, RpcResponse::ChangeSetApplied { .. }),
        "{applied:?}"
    );
    assert_eq!(
        delta_ids(addr, cursor).await,
        ["ITEMCHILD", "ITEMGRAND", "ITEMOTHER", "ITEMROOT"],
        "tag, folder, rating and favourite edits must all reach /api/sync/delta"
    );

    // Undo restamps the same rows, so a client that already pulled the apply sees the revert.
    let after_apply = crate::api::now_ms() + 1;
    std::thread::sleep(std::time::Duration::from_millis(5));
    let state_for_rpc = state.clone();
    let undone = tokio::task::spawn_blocking(move || {
        state_for_rpc.handle_rpc(RpcRequest::UndoChangeSet {
            id: ChangeSetId(4_242),
        })
    })
    .await
    .expect("undo worker");
    assert!(
        matches!(undone, RpcResponse::ChangeSetUndone { .. }),
        "{undone:?}"
    );
    assert_eq!(
        delta_ids(addr, after_apply).await,
        ["ITEMCHILD", "ITEMGRAND", "ITEMOTHER", "ITEMROOT"],
        "undo must restamp every touched item"
    );
}

#[tokio::test]
async fn item_update_patches_and_upload_invalidates_the_index_instead_of_rebuilding_it() {
    use phoenix_core::Query;
    use phoenix_protocol::{RpcRequest, RpcResponse};

    let data = tempfile::tempdir().expect("data dir");
    let state = tree_state().with_data_dir(data.path());
    state.hydrate_index().expect("hydrate");
    assert!(state.is_index_hydrated());
    let addr = spawn_daemon_with(state.clone()).await;
    let before = state.current_epoch();

    let (status, _) = post_json(
        addr,
        "/api/item/update",
        json!({ "id": "1", "favourite": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        state.is_index_hydrated(),
        "an edit patches the index in place, it never drops it"
    );
    assert!(state.current_epoch() > before);

    let (status, uploaded) = post_json(
        addr,
        "/api/item/upload",
        json!({ "filename": "fresh.png", "dataBase64": base64_png(10, 10) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    assert!(!state.is_index_hydrated());

    // The next index-backed request rebuilds once and sees the edit and the upload.
    let favourites = Query {
        filter: phoenix_core::Filter {
            favourite_only: true,
            ..phoenix_core::Filter::default()
        },
        ..Query::default()
    };
    let state_for_rpc = state.clone();
    let (all, fav) = tokio::task::spawn_blocking(move || {
        let all = state_for_rpc.handle_rpc(RpcRequest::OpenQuery {
            query: Query::default(),
        });
        let fav = state_for_rpc.handle_rpc(RpcRequest::OpenQuery { query: favourites });
        (all, fav)
    })
    .await
    .expect("rpc worker");
    match all {
        RpcResponse::QueryOpened { total_count, .. } => assert_eq!(total_count, 5),
        other => panic!("expected QueryOpened, got {other:?}"),
    }
    match fav {
        RpcResponse::QueryOpened { total_count, .. } => assert_eq!(total_count, 2),
        other => panic!("expected QueryOpened, got {other:?}"),
    }
    assert!(state.is_index_hydrated());
}

#[tokio::test]
async fn raw_upload_stream_validates_names_and_reuses_deduplication() {
    let _serial = UPLOADS.lock().await;
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("state")
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(rpc_url(
            addr,
            "/api/item/upload/stream?filename=camera.heic",
        ))
        .header("X-Suzaku-Width", "3024")
        .header("X-Suzaku-Height", "4032")
        .body(b"\0\0\0\x18ftypheic".to_vec())
        .send()
        .await
        .unwrap();
    let original: Value = response.json().await.unwrap();
    assert_eq!(original["data"]["width"], 3024);
    assert_eq!(original["data"]["height"], 4032);
    let path = "/api/item/upload/stream?filename=..%2Fframe.png";
    for url in [path, "/api/item/upload/stream"] {
        let response = client.post(rpc_url(addr, url)).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let mut bytes = png_bytes(25, 30);
    bytes.resize(66 * 1024 * 1024, 0);
    for duplicate in [false, true] {
        let response = client
            .post(rpc_url(addr, path))
            .body(bytes.clone())
            .send()
            .await
            .unwrap();
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["data"]["duplicate"], duplicate, "{body}");
        assert_eq!(body["data"]["name"], "frame");
        assert_eq!(body["data"]["width"], 25);
    }
    let response = client
        .post(rpc_url(
            addr,
            "/api/item/upload/stream?filename=archive.bin",
        ))
        .body(vec![7u8; 33 * 1024 * 1024])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fs::read_dir(data.path().join("staging")).unwrap().count(),
        0
    );
    assert_eq!(
        fs::read_dir(data.path().join("uploads")).unwrap().count(),
        3
    );
}

#[tokio::test]
async fn batch_only_changes_differing_items_restores_and_checks_undo() {
    let state = tree_state();
    let db = state.db.clone();
    db.lock()
        .unwrap()
        .conn()
        .execute_batch(
            "UPDATE items SET seen=0; UPDATE items SET seen=1,modified_at_ms=42 WHERE id=1;",
        )
        .unwrap();
    let addr = spawn_daemon_with(state.clone()).await;
    let path = "/api/item/update-matching";
    let mut request = json!({"folderId":"ROOT","recursive":true,"action":"seen","preview":true});
    let (_, preview) = post_json(addr, path, request.clone()).await;
    assert_eq!(preview["data"], json!({"count":3,"changed":2}));
    request["preview"] = json!(false);
    request["expected"] = json!(3);
    request["expectedChanges"] = json!(2);
    let (code, done) = post_json(addr, path, request.clone()).await;
    assert_eq!(code, StatusCode::OK, "{done}");
    // The edit answers at once and a worker applies it; the phone polls the status.
    assert_eq!(done["data"]["status"], "running", "{done}");
    assert_eq!(done["data"]["total"], 2);
    let key = &done["data"]["changeSetId"];
    let finished = wait_for_batch(addr, &state, key, "complete").await;
    assert_eq!(
        (
            finished["changed"].clone(),
            finished["done"].clone(),
            finished["total"].clone()
        ),
        (json!(2), json!(2), json!(2)),
        "{finished}"
    );
    assert_eq!(finished["action"], "seen");
    assert_eq!(finished["error"], Value::Null);
    assert_eq!(
        db.lock()
            .unwrap()
            .conn()
            .query_row("SELECT modified_at_ms FROM items WHERE id=1", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        42
    );
    let (_, history) = get_json(addr, "/api/changeset/history?limit=5").await;
    assert_eq!(history["data"][0]["changeSetId"], *key);
    assert_eq!(
        get_json(addr, "/api/changeset/status?changeSetId=batch-nope")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(post_json(addr, path, request).await.0, StatusCode::CONFLICT);
    let undo = json!({"changeSetId":key});
    let (code, reverted) = post_json(addr, "/api/changeset/undo", undo.clone()).await;
    assert_eq!(code, StatusCode::OK, "{reverted}");
    assert_eq!(reverted["data"]["status"], "undoing", "{reverted}");
    let undone = wait_for_batch(addr, &state, key, "undone").await;
    assert_eq!(
        (undone["done"].clone(), undone["skipped"].clone()),
        (json!(2), json!(0))
    );
    // Asking again after the answer was lost is harmless.
    let (code, again) = post_json(addr, "/api/changeset/undo", undo).await;
    assert_eq!(
        (code, again["data"]["status"].clone()),
        (StatusCode::OK, json!("undone"))
    );
    let (_, deleted) = post_json(
        addr,
        path,
        json!({"scope":"all","action":"trash","expected":4}),
    )
    .await;
    assert_eq!(deleted["data"]["changed"], 4);
    wait_for_batch(addr, &state, &deleted["data"]["changeSetId"], "complete").await;
    let (_, restored) = post_json(
        addr,
        path,
        json!({"scope":"trash","action":"restore","expected":4}),
    )
    .await;
    assert_eq!(restored["data"]["changed"], 4, "{restored}");
    let key = &restored["data"]["changeSetId"];
    wait_for_batch(addr, &state, key, "complete").await;
    db.lock()
        .unwrap()
        .conn()
        .execute_batch("UPDATE items SET modified_at_ms=77 WHERE id=2;")
        .unwrap();
    assert_eq!(
        post_json(addr, "/api/changeset/undo", json!({"changeSetId":key}))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post_json(addr, path, json!({"scope":"all"})).await.1["data"]["count"],
        4
    );
}

#[tokio::test]
async fn resumes_only_from_the_exact_prefix_and_commits_one_original() {
    let _serial = UPLOADS.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let addr = spawn_daemon_with(
        DaemonState::open_in_memory()
            .unwrap()
            .with_data_dir(dir.path()),
    )
    .await;
    let client = reqwest::Client::new();
    let send = |range: &str, bytes: &'static str| {
        client
            .post(rpc_url(addr, "/api/item/upload/stream?filename=file.bin"))
            .header("Content-Range", range)
            .header("X-Suzaku-Transfer", "abcdef0123456789abcdef0123456789")
            .body(bytes)
            .send()
    };
    assert_eq!(
        send("bytes 0-2/6", "abc").await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        send("bytes 0-2/6", "abc").await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        send("bytes 2-2/6", "ab").await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    crate::api::discard_interrupted_streams(dir.path());
    let probe = send("bytes */6", "")
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(probe["data"]["offset"], 3);
    let final_part = send("bytes 3-5/6", "def").await.unwrap();
    assert_eq!(final_part.status(), StatusCode::OK);
    let entry = fs::read_dir(dir.path().join("uploads"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(entry.path().join("file.bin")).unwrap(), b"abcdef");
    assert_eq!(fs::read_dir(dir.path().join("staging")).unwrap().count(), 0);
}

/// At most two streamed uploads run per process (`STREAMS`); tests that stream take turns.
static UPLOADS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const TRANSFER: &str = "0123456789abcdef0123456789abcdef";

fn blake3_hex(bytes: &[u8]) -> String {
    phoenix_media::hash::blake3_bytes(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[tokio::test]
async fn a_streamed_upload_without_a_length_is_refused() {
    let _serial = UPLOADS.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let addr = spawn_daemon_with(
        DaemonState::open_in_memory()
            .unwrap()
            .with_data_dir(dir.path()),
    )
    .await;
    // reqwest always sets a length for the bodies it can build, so speak HTTP by hand.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    socket
        .write_all(
            format!(
                "POST /api/item/upload/stream?filename=file.bin HTTP/1.1\r\nHost: {addr}\r\n\
                 Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut reply = String::new();
    // The server may close the connection before it has read the body.
    let _ = socket.read_to_string(&mut reply).await;
    let response_status = reply.split_whitespace().nth(1).unwrap().to_owned();
    assert_eq!(response_status, "411", "{reply}");
    assert!(
        !dir.path().join("staging").exists()
            || fs::read_dir(dir.path().join("staging")).unwrap().count() == 0
    );
}

#[tokio::test]
async fn a_client_checksum_must_match_the_stored_file() {
    let _serial = UPLOADS.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let addr = spawn_daemon_with(
        DaemonState::open_in_memory()
            .unwrap()
            .with_data_dir(dir.path()),
    )
    .await;
    let client = reqwest::Client::new();
    let send = |range: &str, bytes: &'static str, hash: &str| {
        client
            .post(rpc_url(addr, "/api/item/upload/stream?filename=file.bin"))
            .header("Content-Range", range)
            .header("X-Suzaku-Transfer", TRANSFER)
            .header("X-Suzaku-Blake3", hash.to_owned())
            .body(bytes)
            .send()
    };
    let wrong = blake3_hex(b"abcdeX");
    assert_eq!(
        send("bytes 0-2/6", "abc", &wrong).await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    let mismatch = send("bytes 3-5/6", "def", &wrong).await.unwrap();
    assert_eq!(mismatch.status(), StatusCode::UNPROCESSABLE_ENTITY);
    // A corrupt transfer is discarded, not left to be resumed into the same bad file.
    assert_eq!(fs::read_dir(dir.path().join("staging")).unwrap().count(), 0);
    assert!(
        !dir.path().join("uploads").exists()
            || fs::read_dir(dir.path().join("uploads")).unwrap().count() == 0
    );
    assert_eq!(
        send("bytes 0-2/6", "abc", "nonsense")
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let right = blake3_hex(b"abcdef");
    assert_eq!(
        send("bytes 0-2/6", "abc", &right).await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        send("bytes 3-5/6", "def", &right).await.unwrap().status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_failed_final_insert_leaves_the_resumed_upload_resumable() {
    let _serial = UPLOADS.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let state = DaemonState::open_in_memory()
        .unwrap()
        .with_data_dir(dir.path());
    let addr = spawn_daemon_with(state.clone()).await;
    let client = reqwest::Client::new();
    let send = |range: &str, bytes: &'static str| {
        client
            .post(rpc_url(addr, "/api/item/upload/stream?filename=file.bin"))
            .header("Content-Range", range)
            .header("X-Suzaku-Transfer", TRANSFER)
            .body(bytes)
            .send()
    };
    assert_eq!(
        send("bytes 0-2/6", "abc").await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    sql(
        &state,
        "CREATE TRIGGER no_inserts BEFORE INSERT ON items BEGIN SELECT RAISE(ABORT,'busy'); END",
    );
    let failed = send("bytes 3-5/6", "def").await.unwrap();
    assert!(failed.status().is_server_error(), "{}", failed.status());
    let staged: Vec<_> = fs::read_dir(dir.path().join("staging"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(staged.len(), 1, "{staged:?}");
    assert_eq!(fs::read(&staged[0]).unwrap(), b"abcdef");
    assert!(
        !dir.path().join("uploads").exists()
            || fs::read_dir(dir.path().join("uploads")).unwrap().count() == 0,
        "the half-stored copy is removed"
    );
    sql(&state, "DROP TRIGGER no_inserts");
    let probe = send("bytes */6", "")
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    // A complete prefix resumes from its last byte, which the phone sends again.
    assert_eq!(probe["data"]["offset"], 5);
    assert_eq!(
        send("bytes 5-5/6", "f").await.unwrap().status(),
        StatusCode::OK
    );
    let entry = fs::read_dir(dir.path().join("uploads"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(entry.path().join("file.bin")).unwrap(), b"abcdef");
    assert_eq!(fs::read_dir(dir.path().join("staging")).unwrap().count(), 0);
}

#[tokio::test]
async fn phone_presets_and_image_edits_round_trip_without_writing_the_library() {
    let data = tempfile::tempdir().unwrap();
    let library = tempfile::tempdir().unwrap();
    let state = tree_state().with_data_dir(data.path());
    set_library_root(&state, library.path());
    let dir = library.path().join("images/ITEMCHILD.info");
    fs::create_dir_all(&dir).unwrap();
    let original = png_bytes(40, 20);
    fs::write(dir.join("child-pic.png"), &original).unwrap();
    sql(
        &state,
        r##"INSERT INTO schema_meta(key,value) VALUES ('folder_colors_json','{"1":"#ff0033"}'),('suzaku_smart_folders','[{"id":"p","tags_any":true,"excluded_tags":["cat"]}]'),('actions_json','[{"id":"a","steps":[{"type":"clear_rating"}]}]')"##,
    );
    let addr = spawn_daemon_with(state.clone()).await;
    let (_, v) = get_json(addr, "/api/library/info?mobile=1").await;
    assert!(
        v["data"]["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "ROOT" && f["color"] == "#ff0033")
    );
    assert_eq!(v["data"]["smartFolders"][0]["excluded_tags"][0], "cat");
    assert_eq!(v["data"]["actions"][0]["steps"][0]["type"], "clear_rating");
    let path = "/api/item/image-edit";
    let edit = json!({"turns":1,"flip_h":true,"crop":{"x":0,"y":0,"w":32768,"h":32768}});
    let body = json!({"id":"ITEMCHILD","imageEdit":edit});
    let guarded = spawn_router(crate::http::build_router_with_auth(
        state,
        Some("test".into()),
    ))
    .await;
    assert_eq!(
        post_json(guarded, path, body.clone()).await.0,
        StatusCode::UNAUTHORIZED
    );
    let mut invalid = body.clone();
    invalid["imageEdit"]["crop"]["w"] = json!(65537);
    assert_eq!(
        post_json(addr, path, invalid).await.0,
        StatusCode::BAD_REQUEST
    );
    let (status, v) = post_json(addr, path, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["data"]["imageEdit"], edit);
    let (_, v) = get_json(addr, "/api/sync/delta?since=0").await;
    assert!(
        v["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["imageEdit"] == edit)
    );
    let mut copy = body;
    copy["copy"] = json!(true);
    let (status, v) = post_json(addr, path, copy).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["data"]["width"], 10);
    assert_eq!(v["data"]["height"], 20);
    assert_ne!(v["data"]["id"], "ITEMCHILD");
    let (_, v) = post_json(
        addr,
        path,
        json!({"id":"ITEMCHILD","imageEdit":{"turns":0,"flip_h":false,"crop":null}}),
    )
    .await;
    assert_eq!(v["data"]["imageEdit"], Value::Null);
    assert_eq!(fs::read(dir.join("child-pic.png")).unwrap(), original);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
}

/// A JPEG whose EXIF carries a GPS block (a latitude of `0x5a` bytes) and orientation 6.
fn jpeg_with_gps(width: u32, height: u32) -> Vec<u8> {
    use image::ImageEncoder;
    let mut exif = b"II*\0".to_vec();
    exif.extend(8u32.to_le_bytes());
    let entry = |tag: u16, kind: u16, count: u32, value: [u8; 4]| {
        let mut e = tag.to_le_bytes().to_vec();
        e.extend(kind.to_le_bytes());
        e.extend(count.to_le_bytes());
        e.extend(value);
        e
    };
    exif.extend(2u16.to_le_bytes());
    exif.extend(entry(0x0112, 3, 1, [6, 0, 0, 0]));
    exif.extend(entry(0x8825, 4, 1, 38u32.to_le_bytes()));
    exif.extend(0u32.to_le_bytes());
    exif.extend(2u16.to_le_bytes());
    exif.extend(entry(1, 2, 2, *b"N\0\0\0"));
    exif.extend(entry(2, 5, 3, 68u32.to_le_bytes()));
    exif.extend(0u32.to_le_bytes());
    exif.extend([0x5a; 24]);
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x * 9 % 256) as u8, (y * 5 % 256) as u8, 60])
    });
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
    encoder.set_exif_metadata(exif).expect("exif");
    encoder
        .write_image(
            image.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgb8,
        )
        .expect("encode jpeg");
    out
}

#[tokio::test]
async fn image_copies_choose_their_format_and_can_drop_the_location() {
    let data = tempfile::tempdir().unwrap();
    let library = tempfile::tempdir().unwrap();
    let state = tree_state().with_data_dir(data.path());
    set_library_root(&state, library.path());
    let dir = library.path().join("images/ITEMROOT.info");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("root-pic.jpg"), jpeg_with_gps(48, 32)).unwrap();
    let addr = spawn_daemon_with(state).await;
    let path = "/api/item/image-edit";
    let edit = json!({"turns":1,"flip_h":false,"crop":null});
    let copy = |extra: Value| {
        let mut body = json!({"id":"ITEMROOT","imageEdit":edit,"copy":true});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        async move { post_json(addr, path, body).await }
    };
    let stored = |ext: &str| -> Vec<u8> {
        let mut found = Vec::new();
        for entry in fs::read_dir(data.path().join("uploads")).unwrap() {
            let entry = entry.unwrap().path();
            for file in fs::read_dir(&entry).unwrap() {
                let file = file.unwrap().path();
                if file.extension().is_some_and(|e| e == ext)
                    && !file.to_string_lossy().contains("_thumbnail")
                {
                    found.push((fs::metadata(&file).unwrap().modified().unwrap(), file));
                }
            }
        }
        found.sort();
        fs::read(&found.last().expect("a stored copy").1).unwrap()
    };
    let has_latitude = |bytes: &[u8]| bytes.windows(8).any(|w| w == [0x5a; 8]);
    // The default keeps the camera data (the source is a JPEG, so the copy is a PNG: EXIF
    // rides along in a PNG eXIf chunk) and a JPEG copy keeps it unless told otherwise.
    let (code, kept) = copy(json!({"format":"jpg"})).await;
    assert_eq!(code, StatusCode::OK, "{kept}");
    assert_eq!(kept["data"]["ext"], "jpg");
    assert!(has_latitude(&stored("jpg")), "location kept by default");
    let (code, clean) = copy(json!({"format":"jpg","removeLocation":true})).await;
    assert_eq!(code, StatusCode::OK, "{clean}");
    assert_eq!(clean["data"]["ext"], "jpg");
    assert_ne!(clean["data"]["id"], kept["data"]["id"]);
    assert!(
        !has_latitude(&stored("jpg")),
        "no latitude in the cleaned copy"
    );
    for (format, ext) in [("png", "png"), ("webp", "webp"), ("JPEG", "jpg")] {
        let (code, body) = copy(json!({"format":format,"removeLocation":true})).await;
        assert_eq!(code, StatusCode::OK, "{format}: {body}");
        assert_eq!(body["data"]["ext"], ext, "{format}");
        assert!(!has_latitude(&stored(ext)), "{format}");
    }
    // Without a format the source decides (a JPEG becomes a PNG), as before.
    let (_, default) = copy(json!({})).await;
    assert_eq!(default["data"]["ext"], "png");
    for bad in [
        json!({"format":"heic"}),
        json!({"format":"gif"}),
        json!({"format":7}),
    ] {
        assert_eq!(copy(bad).await.0, StatusCode::BAD_REQUEST);
    }
    // The options mean nothing for an in-place edit.
    for body in [
        json!({"id":"ITEMROOT","imageEdit":edit,"format":"png"}),
        json!({"id":"ITEMROOT","imageEdit":edit,"removeLocation":true}),
    ] {
        assert_eq!(post_json(addr, path, body).await.0, StatusCode::BAD_REQUEST);
    }
    // Capabilities.
    let (_, info) = get_json(addr, "/api/library/info?mobile=1").await;
    let caps = &info["data"];
    assert_eq!(caps["imageCopyFormats"], json!(["jpg", "png", "webp"]));
    assert_eq!(caps["removeLocation"], true);
    assert_eq!(caps["listDeltaVersion"], 1);
    assert_eq!(caps["batchStatusVersion"], 1);
    assert_eq!(caps["itemBatchUpdate"], json!({"version":1,"maxItems":256}));
    assert_eq!(caps["discoveryName"], Value::Null);
    // The Bonjour name comes from the desktop's server.json.
    fs::write(
        data.path().join("server.json"),
        r#"{"discovery_name":" Studio "}"#,
    )
    .unwrap();
    let (_, info) = get_json(addr, "/api/library/info?mobile=1").await;
    assert_eq!(info["data"]["discoveryName"], "Studio");
}

#[tokio::test]
async fn mobile_similarity_authenticates_and_preserves_structural_ranking() {
    let library = tempfile::tempdir().unwrap();
    let state = tree_state();
    set_library_root(&state, library.path());
    // Same palettes, different placement. The identical picture has a higher ID.
    for (id, reverse) in [
        ("ITEMROOT", true),
        ("ITEMCHILD", false),
        ("ITEMOTHER", false),
    ] {
        let dir = library.path().join(format!("images/{id}.info"));
        fs::create_dir_all(&dir).unwrap();
        let img = image::RgbImage::from_fn(64, 64, |x, _| {
            if (x < 32) ^ reverse {
                image::Rgb([232u8, 30, 20])
            } else {
                image::Rgb([30, 32, 210])
            }
        });
        img.save(dir.join("_thumbnail.png")).unwrap();
    }
    sql(&state,"DELETE FROM item_palettes;
        INSERT INTO item_palettes (item_id,rank,r,g,b,ratio,oklab_bin) SELECT id,0,232,30,20,50,0 FROM items;
        INSERT INTO item_palettes (item_id,rank,r,g,b,ratio,oklab_bin) SELECT id,1,30,32,210,50,0 FROM items;
        UPDATE items SET trashed_at_ms=123 WHERE id=3");
    let gate = state.image_search.clone();
    let unpaired = spawn_daemon_with(state.clone()).await;
    assert_eq!(
        post_json(unpaired, "/api/item/similar", json!({"id":"ITEMCHILD"}))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let addr = spawn_router(crate::http::build_router_with_auth(
        state,
        Some("test".into()),
    ))
    .await;
    let path = "/api/item/similar";
    let body = json!({"id":"ITEMCHILD"});
    assert_eq!(
        post_json(addr, path, body.clone()).await.0,
        StatusCode::UNAUTHORIZED
    );
    let permit = gate
        .try_acquire_many(crate::similar::IMAGE_SEARCH_PERMITS as u32)
        .unwrap();
    let busy = reqwest::Client::new()
        .post(rpc_url(addr, path))
        .bearer_auth("test")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(permit);
    let client = reqwest::Client::new();
    let post = |route: &str, body: Value| {
        let request = client
            .post(rpc_url(addr, route))
            .bearer_auth("test")
            .json(&body);
        async move {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.json::<Value>().await.unwrap()
        }
    };
    let v = post(path, body.clone()).await;
    assert_eq!(v["data"][0]["id"], "ITEMOTHER", "{v}");
    assert_eq!(v["data"][1]["id"], "ITEMROOT");
    assert_eq!(v["data"].as_array().unwrap().len(), 2);

    // A warm search must hydrate current metadata and drop newly trashed results.
    let update = "/api/item/update";
    post(update, json!({"id":"ITEMOTHER","seen":true,"star":4})).await;
    let warm = post(path, body.clone()).await;
    assert_eq!(warm["data"][0]["id"], "ITEMOTHER");
    assert_eq!(warm["data"][0]["seen"], true);
    assert_eq!(warm["data"][0]["star"], 4);
    post(update, json!({"id":"ITEMOTHER","trash":true})).await;
    let remaining = post(path, body).await;
    assert_eq!(remaining["data"].as_array().unwrap().len(), 1);
    assert_eq!(remaining["data"][0]["id"], "ITEMROOT");
}

#[tokio::test]
async fn edit_and_copy_heic_and_webp_without_flattening_the_original() {
    use image::{ImageDecoder, ImageEncoder};
    let data = tempfile::tempdir().unwrap();
    let state = DaemonState::open_in_memory()
        .unwrap()
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state.clone()).await;
    // Synthetic 80x48 red-to-blue gradient, encoded with Apple's HEIC encoder.
    let heic = include_bytes!("../tests/fixtures/gradient.heic");
    let mut webp = Vec::new();
    let mut encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut webp);
    let mut profile = vec![0; 128];
    profile[16..20].copy_from_slice(b"RGB ");
    encoder.set_icc_profile(profile.clone()).unwrap();
    let exif = b"MM\0\x2A\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
    encoder.set_exif_metadata(exif.to_vec()).unwrap();
    encoder
        .write_image(
            &vec![128; 80 * 48 * 4],
            80,
            48,
            image::ExtendedColorType::Rgba8,
        )
        .unwrap();
    for (source, target, bytes) in [("heic", "jpg", &heic[..]), ("webp", "webp", &webp[..])] {
        let (status,upload)=post_json(addr,"/api/item/upload",json!({"filename":format!("Original.{source}"),"dataBase64":base64::engine::general_purpose::STANDARD.encode(bytes)})).await;
        assert_eq!(status, StatusCode::OK, "{upload}");
        let id = upload["data"]["id"].as_str().unwrap();
        assert_eq!(
            upload["data"]["width"],
            if source == "webp" { 48 } else { 80 }
        );
        assert_eq!(
            upload["data"]["height"],
            if source == "webp" { 80 } else { 48 }
        );
        assert!(!upload["data"]["palettes"].as_array().unwrap().is_empty());
        let edit = json!({"turns":1,"flip_h":true,"crop":{"x":0,"y":0,"w":32768,"h":65536}});
        let route = "/api/item/image-edit";
        let (status, saved) = post_json(addr, route, json!({"id":id,"imageEdit":edit})).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["data"]["imageEdit"], edit);
        let (status, copy) =
            post_json(addr, route, json!({"id":id,"imageEdit":edit,"copy":true})).await;
        assert_eq!(status, StatusCode::OK, "{copy}");
        let copy = &copy["data"];
        assert_eq!(copy["ext"], target);
        let path = crate::original::source_path(&state, copy["id"].as_str().unwrap()).unwrap();
        let mut decoder = image::ImageReader::open(path)
            .unwrap()
            .into_decoder()
            .unwrap();
        assert_eq!(
            decoder.orientation().unwrap(),
            image::metadata::Orientation::NoTransforms
        );
        if source == "webp" {
            // Source orientation 6 swaps axes before crop and rotation.
            assert_eq!(decoder.dimensions(), (80, 24));
            assert_eq!(decoder.icc_profile().unwrap(), Some(profile.clone()));
            let carried = decoder.exif_metadata().unwrap().unwrap();
            assert_eq!(&carried[18..20], &[0, 1]);
        } else {
            assert_eq!(decoder.dimensions(), (48, 40));
        }
        assert_eq!(
            fs::read(crate::original::source_path(&state, id).unwrap()).unwrap(),
            bytes
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Funscripts (`/api/item/funscript`)
// ---------------------------------------------------------------------------------------------

const SCRIPT: &str = r#"{"version":"1.0","inverted":false,"range":90,"actions":[{"at":0,"pos":0},{"at":500,"pos":100},{"at":1000,"pos":0}]}"#;
const ROLL: &str = r#"{"actions":[{"at":0,"pos":50},{"at":800,"pos":90}]}"#;

struct FunscriptFixture {
    addr: SocketAddr,
    state: DaemonState,
    library: tempfile::TempDir,
    _data: tempfile::TempDir,
}

/// Video 1 `clip.mp4`, funscript items 2 (`clip`, same folder) and 3 (`other`, another folder)
/// and a script-less video 4 (`solo`), laid out like an adopted Eagle library.
async fn funscript_fixture() -> FunscriptFixture {
    let library = tempfile::tempdir().expect("library dir");
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path())
        .with_library_dir(library.path().join("suzaku"));
    set_library_root(&state, library.path());
    let images = library.path().join("images");
    for (eagle, file, body) in [
        ("EVID0000001", "clip.mp4", "video".to_string()),
        ("ESCR0000002", "clip.funscript", SCRIPT.to_string()),
        ("ESCR0000003", "other.funscript", ROLL.to_string()),
        ("EVID0000004", "solo.mp4", "video".to_string()),
    ] {
        let dir = images.join(format!("{eagle}.info"));
        fs::create_dir_all(&dir).expect("info dir");
        fs::write(dir.join("metadata.json"), b"{}").expect("metadata");
        fs::write(dir.join(file), body).expect("file");
    }
    seed_folder(&state, 10, Some("FOLDERAAAA"), "A", None);
    seed_folder(&state, 11, Some("FOLDERBBBB"), "B", None);
    seed_item(
        &state,
        1,
        "EVID0000001",
        "clip",
        "mp4",
        &[],
        &[FolderId(10)],
    );
    seed_item(
        &state,
        2,
        "ESCR0000002",
        "clip",
        "funscript",
        &[],
        &[FolderId(10)],
    );
    seed_item(
        &state,
        3,
        "ESCR0000003",
        "other",
        "funscript",
        &[],
        &[FolderId(11)],
    );
    seed_item(
        &state,
        4,
        "EVID0000004",
        "solo",
        "mp4",
        &[],
        &[FolderId(11)],
    );
    FunscriptFixture {
        addr: spawn_daemon_with(state.clone()).await,
        state,
        library,
        _data: data,
    }
}

fn add_sidecar(fixture: &FunscriptFixture, name: &str, body: &str) {
    let dir = fixture.library.path().join("images/EVID0000001.info");
    fs::write(dir.join(name), body).expect("sidecar");
}

#[tokio::test]
async fn funscript_is_404_when_nothing_matches_and_the_route_is_advertised() {
    let fixture = funscript_fixture().await;
    // A video with no script of its own, and none named like it in its folder.
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=4").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "no funscript");
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=999").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (_, info) = get_json(fixture.addr, "/api/library/info?mobile=1").await;
    assert_eq!(info["data"]["funscriptVersion"], 1);
}

#[tokio::test]
async fn a_funscript_item_in_the_same_folder_is_found_by_name() {
    let fixture = funscript_fixture().await;
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=EVID0000001").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["source"], "library");
    assert_eq!(data["libraryItemId"], "2");
    assert_eq!(data["name"], "clip.funscript");
    assert_eq!(data["offsetMs"], 0);
    assert_eq!(data["inverted"], false);
    assert_eq!(data["axes"]["main"]["actions"].as_array().unwrap().len(), 3);
    assert_eq!(data["axes"]["main"]["range"], 90);
}

#[tokio::test]
async fn a_file_next_to_the_video_beats_a_library_item_and_brings_its_axes() {
    let fixture = funscript_fixture().await;
    add_sidecar(&fixture, "clip.funscript", ROLL);
    add_sidecar(&fixture, "clip.roll.funscript", ROLL);
    add_sidecar(&fixture, "clip.twist.funscript", "not json");
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["source"], "sidecar");
    assert_eq!(data["libraryItemId"], Value::Null);
    let axes = data["axes"].as_object().unwrap();
    assert!(axes.contains_key("main") && axes.contains_key("roll"));
    assert!(
        !axes.contains_key("twist"),
        "a broken sibling axis is skipped"
    );
    assert_eq!(axes["main"]["actions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_video_renamed_in_the_catalog_still_finds_scripts_named_after_its_file() {
    let fixture = funscript_fixture().await;
    let nfd = format!("{}.funscript", "E\u{301}te\u{301}");
    for (id, eagle, name, files) in [
        (5, "EVID0000005", "new", ["old.mp4", "old.funscript"]),
        // A decomposed (macOS) script name beside a composed catalog name.
        (6, "EVID0000006", "Été", ["Été.mp4", nfd.as_str()]),
    ] {
        let dir = fixture.library.path().join(format!("images/{eagle}.info"));
        fs::create_dir_all(&dir).expect("info dir");
        fs::write(dir.join("metadata.json"), b"{}").expect("metadata");
        fs::write(dir.join(files[0]), "video").expect("video");
        fs::write(dir.join(files[1]), SCRIPT).expect("script");
        seed_item(&fixture.state, id, eagle, name, "mp4", &[], &[FolderId(11)]);
        let (status, body) = get_json(fixture.addr, &format!("/api/item/funscript?id={id}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["source"], "sidecar");
        assert_eq!(body["data"]["name"], files[1]);
    }
}

#[tokio::test]
async fn a_broken_main_script_is_reported_not_hidden() {
    let fixture = funscript_fixture().await;
    add_sidecar(&fixture, "clip.funscript", "{ nope");
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("not valid funscript JSON")
    );
}

fn link_file_target(fixture: &FunscriptFixture, path: &FsPath) {
    let db = fixture.state.db.lock().expect("lock db");
    phoenix_db::funscript::set_target(
        db.conn(),
        ItemId(1),
        &phoenix_db::funscript::LinkTarget::File(path.to_string_lossy().into_owned()),
        "picked.funscript",
        1,
    )
    .expect("link file");
}

#[cfg(unix)]
#[tokio::test]
async fn funscript_sidecar_symlinks_that_leave_the_library_are_forbidden() {
    let fixture = funscript_fixture().await;
    let outside = tempfile::tempdir().expect("outside dir");
    let secret = outside.path().join("secret.funscript");
    fs::write(&secret, SCRIPT).expect("secret");
    let dir = fixture.library.path().join("images/EVID0000001.info");

    // The main sidecar is a symlink out of the library.
    std::os::unix::fs::symlink(&secret, dir.join("clip.funscript")).expect("link");
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.to_string().contains("actions"), "{body}");

    // An axis sibling that is a symlink is refused too, not skipped.
    fs::remove_file(dir.join("clip.funscript")).expect("unlink");
    fs::write(dir.join("clip.funscript"), SCRIPT).expect("plain main");
    std::os::unix::fs::symlink(&secret, dir.join("clip.roll.funscript")).expect("axis link");
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // A link that stays inside the item folder is refused as well (plain files only).
    fs::remove_file(dir.join("clip.roll.funscript")).expect("unlink axis");
    fs::remove_file(dir.join("clip.funscript")).expect("unlink main");
    fs::write(dir.join("real.funscript"), SCRIPT).expect("real");
    std::os::unix::fs::symlink(dir.join("real.funscript"), dir.join("clip.funscript"))
        .expect("inner link");
    let (status, _) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[cfg(unix)]
#[tokio::test]
async fn a_funscript_library_item_that_is_a_symlink_out_of_the_library_is_forbidden() {
    let fixture = funscript_fixture().await;
    let outside = tempfile::tempdir().expect("outside dir");
    let secret = outside.path().join("secret.funscript");
    fs::write(&secret, SCRIPT).expect("secret");
    let script_dir = fixture.library.path().join("images/ESCR0000002.info");
    fs::remove_file(script_dir.join("clip.funscript")).expect("remove real script");
    std::os::unix::fs::symlink(&secret, script_dir.join("clip.funscript")).expect("link");

    // Found by name as a library funscript item (source: library) ...
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // ... and when it is picked by hand.
    let (status, body) = post_json(
        fixture.addr,
        "/api/item/funscript",
        json!({ "id": "1", "libraryItemId": "2" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn a_picked_funscript_file_outside_the_library_is_forbidden() {
    let fixture = funscript_fixture().await;
    let outside = tempfile::tempdir().expect("outside dir");
    let external = outside.path().join("external.funscript");
    fs::write(&external, SCRIPT).expect("external");
    link_file_target(&fixture, &external);
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.to_string().contains("actions"), "{body}");

    // `..` out of the library does not slip through the lexical prefix.
    let sneaky = fixture
        .library
        .path()
        .join("images/../../")
        .join(outside.path().file_name().unwrap())
        .join("external.funscript");
    link_file_target(&fixture, &sneaky);
    let (status, _) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[cfg(unix)]
#[tokio::test]
async fn a_picked_funscript_file_symlink_is_forbidden_even_inside_the_library() {
    let fixture = funscript_fixture().await;
    let outside = tempfile::tempdir().expect("outside dir");
    let secret = outside.path().join("secret.funscript");
    fs::write(&secret, SCRIPT).expect("secret");

    // A symlink inside the library that points outside it.
    let out_link = fixture.library.path().join("out.funscript");
    std::os::unix::fs::symlink(&secret, &out_link).expect("out link");
    link_file_target(&fixture, &out_link);
    let (status, _) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A symlinked directory in the middle of the path.
    let dir_link = fixture.library.path().join("outdir");
    std::os::unix::fs::symlink(outside.path(), &dir_link).expect("dir link");
    link_file_target(&fixture, &dir_link.join("secret.funscript"));
    let (status, _) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A symlink to a file that is itself inside the library: plain files only.
    let inner = fixture.library.path().join("inner.funscript");
    fs::write(&inner, SCRIPT).expect("inner");
    let inner_link = fixture.library.path().join("inner-link.funscript");
    std::os::unix::fs::symlink(&inner, &inner_link).expect("inner link");
    link_file_target(&fixture, &inner_link);
    let (status, _) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_picked_funscript_file_inside_the_library_is_still_served() {
    let fixture = funscript_fixture().await;
    let inside = fixture.library.path().join("picked.funscript");
    fs::write(&inside, SCRIPT).expect("picked");
    link_file_target(&fixture, &inside);
    let (status, body) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["source"], "manual");
    assert_eq!(body["data"]["name"], "picked.funscript");
    assert_eq!(
        body["data"]["axes"]["main"]["actions"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn a_manual_library_choice_beats_the_sidecar_and_clear_reverts() {
    let fixture = funscript_fixture().await;
    add_sidecar(&fixture, "clip.funscript", SCRIPT);
    let (status, body) = post_json(
        fixture.addr,
        "/api/item/funscript",
        json!({ "id": "1", "libraryItemId": "3", "offsetMs": -250, "inverted": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["source"], "manual");
    assert_eq!(data["libraryItemId"], "3");
    assert_eq!(data["offsetMs"], -250);
    assert_eq!(data["inverted"], true);
    assert_eq!(data["axes"]["main"]["actions"].as_array().unwrap().len(), 2);
    let (_, again) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(again["data"]["source"], "manual", "the choice persists");

    let (status, body) = post_json(
        fixture.addr,
        "/api/item/funscript",
        json!({ "id": "1", "clear": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["source"], "sidecar",
        "clearing reverts to automatic"
    );
    assert_eq!(body["data"]["offsetMs"], -250, "tuning is kept");
}

#[tokio::test]
async fn a_script_uploaded_from_the_phone_is_kept_outside_the_library() {
    let fixture = funscript_fixture().await;
    let script: Value = serde_json::from_str(SCRIPT).unwrap();
    let (status, body) = post_json(
        fixture.addr,
        "/api/item/funscript",
        json!({ "id": "1", "name": "phone.funscript", "script": script, "axis": "main" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["source"], "manual");
    assert_eq!(body["data"]["name"], "phone.funscript");
    assert_eq!(body["data"]["libraryItemId"], Value::Null);
    assert!(
        fixture
            .library
            .path()
            .join("suzaku/funscripts/1.funscript")
            .is_file()
    );
    assert!(!fixture._data.path().join("funscripts/1.funscript").exists());
    // Original media and sidecars stay untouched.
    let library_files: Vec<_> =
        fs::read_dir(fixture.library.path().join("images/EVID0000001.info"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
    assert!(
        !library_files.iter().any(|f| f.ends_with(".funscript")),
        "{library_files:?}"
    );

    post_json(
        fixture.addr,
        "/api/item/funscript",
        json!({ "id": "1", "clear": true }),
    )
    .await;
    assert!(
        !fixture
            .library
            .path()
            .join("suzaku/funscripts/1.funscript")
            .exists(),
        "clear removes the upload"
    );
}

#[tokio::test]
async fn funscript_posts_reject_bad_input() {
    let fixture = funscript_fixture().await;
    let cases = [
        json!({ "libraryItemId": "2" }),
        json!({ "id": "1", "libraryItemId": "1" }),
        json!({ "id": "1", "script": { "actions": [] } }),
        json!({ "id": "1", "script": { "actions": [{"at":0,"pos":1}] }, "axis": "roll" }),
        json!({ "id": "1", "clear": true, "libraryItemId": "2" }),
        json!({ "id": "1", "offsetMs": 99_999_999 }),
        json!({ "id": "1", "inverted": "yes" }),
    ];
    for case in cases {
        let (status, body) = post_json(fixture.addr, "/api/item/funscript", case.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case} -> {body}");
    }
    let (status, _) = post_json(
        fixture.addr,
        "/api/item/funscript",
        json!({ "id": "999", "clear": true }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn funscript_post_needs_the_bearer_token_even_on_loopback() {
    let state = DaemonState::open_in_memory().expect("state");
    let addr = spawn_router(build_router_with_options(
        state,
        RouterOptions {
            bearer_token: Some("secret".to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;
    let (status, _) = post_json(
        addr,
        "/api/item/funscript",
        json!({ "id": "1", "clear": true }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_phone_can_list_funscript_items_and_save_only_the_settings() {
    let fixture = funscript_fixture().await;
    // The phone's candidate list: funscript items in the video's folder.
    let (status, body) = get_json(
        fixture.addr,
        "/api/item/list?ext=funscript&folders=FOLDERAAAA&limit=40",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ids_of(&body["data"]), ["ESCR0000002"], "{body}");
    // Posting only offset / inverted saves the per-video settings and answers like the GET.
    let (status, body) = post_json(
        fixture.addr,
        "/api/item/funscript",
        json!({ "id": "1", "offsetMs": 150, "inverted": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["source"], "library",
        "no choice was made, matching stays automatic"
    );
    assert_eq!(
        (
            body["data"]["offsetMs"].clone(),
            body["data"]["inverted"].clone()
        ),
        (json!(150), json!(true))
    );
    let (_, again) = get_json(fixture.addr, "/api/item/funscript?id=1").await;
    assert_eq!(again["data"]["offsetMs"], 150);
}

// The local tagger's write path: provenance, batch delta, tag management
// ---------------------------------------------------------------------------------------------

const LOCAL: &str = "rpc-token";
const PHONE: &str = "mobile-token";

async fn post_as(addr: SocketAddr, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .post(rpc_url(addr, path))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("api post");
    let status = response.status();
    let body = response.json().await.expect("api json");
    (status, body)
}

fn tag_row(state: &DaemonState, item: u32, tag: &str) -> Option<(bool, String, Option<i64>)> {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row(
            "SELECT it.suggested, it.source, it.confidence_bps FROM item_tags it
               JOIN tags t ON t.id = it.tag_id WHERE it.item_id = ?1 AND t.name = ?2",
            rusqlite::params![item, tag],
            |row| Ok((row.get::<_, i64>(0)? != 0, row.get(1)?, row.get(2)?)),
        )
        .ok()
}

fn tags_text(state: &DaemonState, item: u32) -> String {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row("SELECT tags_text FROM items WHERE id = ?1", [item], |row| {
            row.get(0)
        })
        .expect("tags_text")
}

fn modified_at(state: &DaemonState, item: u32) -> i64 {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row(
            "SELECT modified_at_ms FROM items WHERE id = ?1",
            [item],
            |row| row.get(0),
        )
        .expect("modified")
}

/// How many items the in-memory index says carry `tag`.
fn index_count(state: &DaemonState, tag: u32) -> u32 {
    let response = state.handle_rpc(phoenix_protocol::RpcRequest::OpenQuery {
        query: phoenix_core::Query {
            filter: phoenix_core::Filter {
                tags: vec![phoenix_core::TagPredicate::Has(TagId(tag))],
                ..Default::default()
            },
            sort_key: phoenix_core::SortKey::CreatedAt,
            sort_dir: phoenix_core::SortDir::Desc,
        },
    });
    match response {
        phoenix_protocol::RpcResponse::QueryOpened { total_count, .. } => total_count,
        other => panic!("{other:?}"),
    }
}

fn tag_id(state: &DaemonState, name: &str) -> Option<u32> {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row("SELECT id FROM tags WHERE name = ?1", [name], |row| {
            row.get(0)
        })
        .ok()
}

async fn tagger_daemon() -> (SocketAddr, DaemonState) {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_item(&state, 1, "EAGLE0000001", "one", "jpg", &["cat"], &[]);
    seed_item(&state, 2, "EAGLE0000002", "two", "jpg", &[], &[]);
    seed_item(&state, 3, "EAGLE0000003", "three", "jpg", &[], &[]);
    state.hydrate_index().expect("hydrate");
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    (addr, state)
}

#[tokio::test]
async fn item_update_stamps_the_source_and_confidence_of_the_local_token_only() {
    let (addr, state) = tagger_daemon().await;
    let update = |token: &'static str, body: Value| post_as(addr, "/api/item/update", token, body);

    // A paired phone cannot name a provenance in any of the three places.
    for body in [
        json!({"id":"EAGLE0000002","addTags":["fox"],"source":"ai:wd3-v1"}),
        json!({"id":"EAGLE0000002","addTags":["fox"],"confidence":0.5}),
        json!({"id":"EAGLE0000002","addTags":[{"name":"fox","confidence":0.5}]}),
    ] {
        let (status, body) = update(PHONE, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    assert!(tag_row(&state, 2, "fox").is_none(), "nothing was written");

    // Its plain adds keep the `mobile` source.
    let (status, body) = update(PHONE, json!({"id":"EAGLE0000002","addTags":["fox"]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        tag_row(&state, 2, "fox"),
        Some((false, "mobile".into(), None))
    );

    // The local token stamps its own, with a default and a per-tag confidence.
    let (status, body) = update(
        LOCAL,
        json!({"id":"EAGLE0000003","addTags":["owl",{"name":"hawk","confidence":0.25}],
               "source":"ai:wd3-v1","confidence":0.9}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tagsAdded"], json!(["owl", "hawk"]));
    assert_eq!(
        tag_row(&state, 3, "owl"),
        Some((false, "ai:wd3-v1".into(), Some(9000)))
    );
    assert_eq!(
        tag_row(&state, 3, "hawk"),
        Some((false, "ai:wd3-v1".into(), Some(2500)))
    );

    // Bad provenance is refused.
    for body in [
        json!({"id":"EAGLE0000003","addTags":["x"],"source":"user"}),
        json!({"id":"EAGLE0000003","addTags":["x"],"source":"Mobile"}),
        json!({"id":"EAGLE0000003","addTags":["x"],"source":""}),
        json!({"id":"EAGLE0000003","addTags":["x"],"confidence":0.5}),
        json!({"id":"EAGLE0000003","addTags":["x"],"source":"ai:x","confidence":1.5}),
        json!({"id":"EAGLE0000003","addTags":[{"confidence":0.5}],"source":"ai:x"}),
    ] {
        let (status, body) = update(LOCAL, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert!(tag_row(&state, 3, "x").is_none());
}

#[tokio::test]
async fn a_tag_the_item_already_has_keeps_its_provenance() {
    let (addr, state) = tagger_daemon().await;
    // Item 1 carries `cat` from "test"; give item 2 a suggestion from an earlier model.
    sql(
        &state,
        "INSERT INTO tags (name, group_id) VALUES ('maybe', NULL);
         INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
           SELECT 2, id, 1, 'ai:old', 5, 4000 FROM tags WHERE name = 'maybe';",
    );
    let (status, body) = post_as(
        addr,
        "/api/item/update",
        LOCAL,
        json!({"id":"EAGLE0000001","addTags":["cat","dog"],"source":"ai:wd3-v1","confidence":0.8}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tagsAdded"], json!(["dog"]));
    assert_eq!(
        tag_row(&state, 1, "cat"),
        Some((false, "test".into(), None))
    );
    assert_eq!(
        tag_row(&state, 1, "dog"),
        Some((false, "ai:wd3-v1".into(), Some(8000)))
    );

    // A model's add leaves another model's suggestion alone...
    let (_, body) = post_as(
        addr,
        "/api/item/update",
        LOCAL,
        json!({"id":"EAGLE0000002","addTags":["maybe"],"source":"ai:wd3-v1"}),
    )
    .await;
    assert_eq!(body["data"]["tagsAdded"], json!([]));
    assert_eq!(body["data"]["updated"], false);
    assert_eq!(
        tag_row(&state, 2, "maybe"),
        Some((true, "ai:old".into(), Some(4000)))
    );
    // ...while a person adding it on the phone confirms it, as before.
    let (_, body) = post_as(
        addr,
        "/api/item/update",
        PHONE,
        json!({"id":"EAGLE0000002","addTags":["maybe"]}),
    )
    .await;
    assert_eq!(body["data"]["updated"], true);
    assert_eq!(
        tag_row(&state, 2, "maybe"),
        Some((false, "mobile".into(), None))
    );
}

#[tokio::test]
async fn item_update_patches_the_index_instead_of_dropping_it() {
    let (addr, state) = tagger_daemon().await;
    let cat = tag_id(&state, "cat").unwrap();
    assert_eq!(index_count(&state, cat), 1);
    let epoch = state.current_epoch();
    let (status, body) = post_as(
        addr,
        "/api/item/update",
        LOCAL,
        json!({"id":"EAGLE0000002","addTags":["cat"],"source":"ai:wd3-v1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        state.is_index_hydrated(),
        "one edit must not drop the index"
    );
    assert!(state.current_epoch() > epoch);
    assert_eq!(index_count(&state, cat), 2);
    let (_, _) = post_as(
        addr,
        "/api/item/update",
        LOCAL,
        json!({"id":"EAGLE0000001","removeTags":["cat"]}),
    )
    .await;
    assert!(state.is_index_hydrated());
    assert_eq!(index_count(&state, cat), 1);
}

#[tokio::test]
async fn batch_tag_edits_and_drops_publish_one_epoch_and_match_rebuilds() {
    let dir = tempfile::tempdir().unwrap();
    let state = DaemonState::open_lazy(&dir.path().join("tags.db")).unwrap();
    seed_item(&state, 1, "EAGLE0000001", "one", "jpg", &["cat"], &[]);
    seed_item(&state, 2, "EAGLE0000002", "two", "jpg", &[], &[]);
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let edit = |body| post_as(addr, "/api/item/tags", LOCAL, body);
    let before = state.current_epoch();
    let (status, body) =
        edit(json!({"source":"ai:test","ids":["1","2"], "addTags":["a","b"]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!state.is_index_hydrated());
    assert_eq!(state.current_epoch(), before + 1);
    assert_eq!(state.index.read().unwrap().epoch, before + 1);
    state.hydrate_index().unwrap();

    let snapshot = || {
        let index = state.index.read().unwrap();
        let mut confirmed = index.bitmaps.by_tag.clone();
        confirmed.retain(|_, ids| !ids.is_empty());
        (
            confirmed,
            index.bitmaps.by_suggested_tag.clone(),
            index.bitmaps.tagged.clone(),
            index.columns.modified_at_ms.clone(),
            index.orders.by_modified_desc.clone(),
        )
    };
    let before = state.current_epoch();
    let (status, body) = edit(json!({"source":"ai:test","suggested":true, "items":[
        {"id":"1", "removeTags":["a","b"], "addTags":["a"]},
        {"id":"1", "removeTags":["a"], "addTags":["b"]},
        {"id":"2", "removeTags":["a"], "addTags":["a"]}
    ]}))
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 3);
    assert_eq!(state.current_epoch(), before + 1);
    assert_eq!(state.index.read().unwrap().epoch, before + 1);
    let patched = snapshot();
    assert_eq!(patched.2.iter().collect::<Vec<_>>(), [1, 2]);
    state.hydrate_index().unwrap();
    assert_eq!(snapshot(), patched);

    let before = state.current_epoch();
    let (status, body) = post_as(
        addr,
        "/api/tag/delete",
        LOCAL,
        json!({"names":["a","b"], "force":true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(state.current_epoch(), before + 1);
    assert_eq!(state.index.read().unwrap().epoch, before + 1);
    let patched = snapshot();
    assert_eq!(patched.2.iter().collect::<Vec<_>>(), [1]);
    assert!(patched.1.is_empty());
    state.hydrate_index().unwrap();
    assert_eq!(snapshot(), patched);
}

#[tokio::test]
async fn batch_tag_delta_applies_in_one_call_with_provenance() {
    let (addr, state) = tagger_daemon().await;
    let cat = tag_id(&state, "cat").unwrap();
    let before = modified_at(&state, 3);
    let (status, body) = post_as(
        addr,
        "/api/item/tags",
        LOCAL,
        json!({"ids":["EAGLE0000001","EAGLE0000002","3","NOPE"],
               "addTags":["cat",{"name":"fox","confidence":0.5}],"removeTags":["ghost"],
               "source":"ai:wd3-v1","confidence":0.75}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["requested"], 4);
    assert_eq!(data["updated"], 3);
    assert_eq!(data["tagsAdded"], 5);
    assert_eq!(data["createdTags"], json!(["fox"]));
    let results = data["results"].as_array().unwrap();
    assert_eq!(
        results[0]["added"],
        json!(["fox"]),
        "item 1 already had cat"
    );
    assert_eq!(results[0]["skipped"], json!(["cat"]));
    assert_eq!(results[1]["added"], json!(["cat", "fox"]));
    assert_eq!(results[3]["error"], "not found");
    // Provenance: the existing tag is untouched, the new ones carry source and confidence.
    assert_eq!(
        tag_row(&state, 1, "cat"),
        Some((false, "test".into(), None))
    );
    assert_eq!(
        tag_row(&state, 2, "cat"),
        Some((false, "ai:wd3-v1".into(), Some(7500)))
    );
    assert_eq!(
        tag_row(&state, 3, "fox"),
        Some((false, "ai:wd3-v1".into(), Some(5000)))
    );
    // Search text and the sync stamp follow the tags; the index was patched, not dropped.
    assert_eq!(tags_text(&state, 2), "cat fox");
    assert!(modified_at(&state, 3) > before);
    assert!(state.is_index_hydrated());
    assert_eq!(index_count(&state, cat), 3);
    let fox = tag_id(&state, "fox").unwrap();
    assert_eq!(index_count(&state, fox), 3);

    // Nothing new: no write, no new modification time.
    let stamp = modified_at(&state, 2);
    let (status, body) = post_as(
        addr,
        "/api/item/tags",
        LOCAL,
        json!({"ids":["EAGLE0000002"],"addTags":["cat"],"source":"ai:wd3-v1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 0);
    assert_eq!(modified_at(&state, 2), stamp);

    // Per-item deltas, removal (case-insensitive) and a tag the library may not create.
    let (status, body) = post_as(
        addr,
        "/api/item/tags",
        LOCAL,
        json!({"items":[
                {"id":"EAGLE0000002","removeTags":["FOX"]},
                {"id":"EAGLE0000003","addTags":["brand-new"],"source":"ai:other"}],
               "source":"ai:wd3-v1","createTags":false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results = body["data"]["results"].as_array().unwrap();
    assert_eq!(results[0]["removed"], json!(["FOX"]));
    assert_eq!(results[1]["error"], "unknown tag brand-new");
    assert!(tag_row(&state, 2, "fox").is_none());
    assert_eq!(index_count(&state, fox), 2);
    assert!(tag_id(&state, "brand-new").is_none());
}

#[tokio::test]
async fn replaying_a_tag_batch_recovers_its_original_delta_without_reapplying() {
    let (addr, state) = tagger_daemon().await;
    let route = "/api/item/tags";
    let write = |body| post_as(addr, route, LOCAL, body);
    let body = json!({"requestId":"one", "ids":[2], "addTags":["cat"], "source":"ai:test"});
    let (status, first) = write(body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["data"]["tagsAdded"], 1);
    let _ = write(json!({"ids":[2],"removeTags":["cat"]})).await;
    let stamp = modified_at(&state, 2);
    let epoch = state.current_epoch();
    assert_eq!(write(body).await.1, first);
    let lookup = json!({"receipt":"one"});
    assert_eq!(write(lookup.clone()).await.1, first);
    assert_eq!(
        post_as(addr, route, PHONE, lookup.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        write(json!({"requestId":"one","ids":[1],"removeTags":["cat"]}))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(state.current_epoch(), epoch);
    assert_eq!(modified_at(&state, 2), stamp);
    assert!(tag_row(&state, 2, "cat").is_none());
    assert!(tag_row(&state, 1, "cat").is_some());
    for i in 0..8 {
        let (status, _) =
            write(json!({"requestId":format!("q{i}"),"ids":[2],"removeTags":["cat"]})).await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(write(lookup).await.0, StatusCode::NOT_FOUND);
    assert_eq!(write(json!({"receipt":"q0"})).await.0, StatusCode::OK);
}

#[tokio::test]
async fn browsing_sees_only_committed_rows_while_the_writer_is_busy() {
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let state = DaemonState::open_lazy(&dir.path().join("live.db")).unwrap();
    seed_item(&state, 1, "EG1", "committed", "jpg", &["cat"], &[]);
    let addr = spawn_daemon_with(state.clone()).await;
    let (ready, started) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let writer = tokio::task::spawn_blocking(move || {
        let mut db = state.lock_db().unwrap();
        let tx = db.conn_mut().transaction().unwrap();
        tx.execute("UPDATE items SET name='changed' WHERE id=1", [])
            .unwrap();
        ready.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(15)).unwrap();
        tx.commit().unwrap();
    });
    started.await.unwrap();
    let reads = tokio::time::timeout(Duration::from_secs(5), async {
        let (status, info) = get_json(addr, "/api/item/info?id=EG1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(info["data"]["name"], "committed");
        let (_, list) = get_json(addr, "/api/item/list").await;
        assert_eq!(list["data"][0]["name"], "committed");
        let (status, _) = get_json(addr, "/api/sync/delta").await;
        assert_eq!(status, StatusCode::OK);
    })
    .await;
    release.send(()).unwrap();
    writer.await.unwrap();
    reads.expect("a browse request waited for the writer");
    let (_, info) = get_json(addr, "/api/item/info?id=EG1").await;
    assert_eq!(info["data"]["name"], "changed");
}

#[tokio::test]
async fn tag_rollback_preserves_user_changes_and_accepted_suggestions() {
    let (addr, state) = tagger_daemon().await;
    let write = |body| post_as(addr, "/api/item/tags", LOCAL, body);
    let (status, result) = write(json!({
        "source":"ai:malform", "suggested":true, "ids":[1,2,3],
        "addTags":[{"name":"cat","confidence":0.81}],
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["data"]["tagsAdded"], 2);
    let cat = tag_id(&state, "cat").unwrap();
    assert_eq!(index_count(&state, cat), 1);
    assert_eq!(
        tag_row(&state, 2, "cat"),
        Some((true, "ai:malform".into(), Some(8100)))
    );
    let (status, _) = post_as(
        addr,
        "/api/item/update",
        PHONE,
        json!({"id":"2","addTags":["cat"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, result) = write(json!({
        "ids":[1,2,3], "removeTags":["cat"], "removeSource":"ai:malform",
        "suggested":true,
    }))
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["data"]["tagsRemoved"], 1);
    assert_eq!(
        tag_row(&state, 1, "cat"),
        Some((false, "test".into(), None))
    );
    assert_eq!(
        tag_row(&state, 2, "cat"),
        Some((false, "mobile".into(), None))
    );
    assert_eq!(tag_row(&state, 3, "cat"), None);
    assert_eq!(index_count(&state, cat), 2);
    let (_, result) =
        write(json!({"ids":[1,2], "removeTags":["cat"], "removeSource":"ai:wd3-v1"})).await;
    assert_eq!(result["data"]["tagsRemoved"], 0);
    assert_eq!(result["data"]["results"][1]["skipped"], json!(["cat"]));
    assert_eq!(index_count(&state, cat), 2);
}

#[tokio::test]
async fn tag_batch_preflights_each_item_before_removing_or_adding() {
    let (addr, state) = tagger_daemon().await;
    let before = modified_at(&state, 1);
    let (status, result) = post_as(
        addr,
        "/api/item/tags",
        LOCAL,
        json!({
            "source":"ai:wd3-v1", "createTags":false, "items":[
                {"id":1, "removeTags":["cat"], "addTags":["cat","unknown"]},
                {"id":2, "addTags":["cat"]},
            ],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["data"]["updated"], 1);
    assert_eq!(result["data"]["results"][0]["error"], "unknown tag unknown");
    assert_eq!(modified_at(&state, 1), before);
    assert_eq!(
        tag_row(&state, 1, "cat"),
        Some((false, "test".into(), None))
    );
    let (_, result) = post_as(
        addr,
        "/api/item/tags",
        LOCAL,
        json!({
            "ids":[1,2], "removeSource":"ai:wd3-v1", "removeTags":["cat"],
        }),
    )
    .await;
    assert_eq!(result["data"]["tagsRemoved"], 1);
    assert_eq!(tags_text(&state, 1), "cat");
    assert_eq!(tags_text(&state, 2), "");
}

#[tokio::test]
async fn batch_tag_delta_is_refused_without_the_local_token_or_a_source() {
    let (addr, state) = tagger_daemon().await;
    let body = json!({"ids":["EAGLE0000002"],"addTags":["fox"],"source":"ai:wd3-v1"});
    let (status, _) = post_as(addr, "/api/item/tags", PHONE, body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let response = reqwest::Client::new()
        .post(rpc_url(addr, "/api/item/tags"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    for body in [
        json!({"ids":["EAGLE0000002"],"addTags":["fox"]}),
        json!({"ids":["EAGLE0000002"],"items":[],"source":"ai:x"}),
        json!({"ids":[],"addTags":["fox"],"source":"ai:x"}),
        json!({"ids":["EAGLE0000002"],"addTags":["fox"],"source":"mobile"}),
        json!({"ids":[{}],"addTags":["fox"],"source":"ai:x"}),
        json!({"ids":[1],"removeTags":["cat"],"removeSource":null}),
        json!({"ids":[1],"removeTags":["cat"],"removeSource":"  "}),
        json!({"ids":[1],"removeTags":["cat"],"removeSource":"user"}),
        json!({"items":[{"id":1,"removeSource":"ai:x","removeTags":["cat"]}]}),
        json!({"ids":[1],"suggested":"true","addTags":["cat"],"source":"ai:x"}),
        json!({"ids":vec![1; 10_001],"removeTags":["cat"]}),
        json!({"ids":vec![1; 10_000],"removeTags":vec!["cat"; 26]}),
    ] {
        let (status, body) = post_as(addr, "/api/item/tags", LOCAL, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert!(tag_row(&state, 2, "fox").is_none());
}

#[tokio::test]
async fn tags_are_created_with_a_group_regrouped_and_deleted() {
    let (addr, state) = tagger_daemon().await;
    sql(
        &state,
        "INSERT INTO tag_groups (name, color_hex, collapsed_by_default) VALUES ('Species', '#112233', 0);",
    );
    let group = |name: &str| -> Option<String> {
        state
            .db
            .lock()
            .unwrap()
            .conn()
            .query_row(
                "SELECT g.name FROM tags t JOIN tag_groups g ON g.id = t.group_id WHERE t.name = ?1",
                [name],
                |row| row.get(0),
            )
            .ok()
    };

    // Create with an existing group (by name, any case) and a batch with a new group.
    let (status, body) = post_as(
        addr,
        "/api/tag",
        LOCAL,
        json!({"name":"fox","group":"species"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tags"][0]["created"], true);
    assert_eq!(body["data"]["tags"][0]["group"], "Species");
    assert_eq!(group("fox").as_deref(), Some("Species"));
    let (status, body) = post_as(
        addr,
        "/api/tag",
        LOCAL,
        json!({"tags":[{"name":"owl","group":"Birds","createGroup":true},{"name":"loose"},"cat"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["createdGroups"], json!(["Birds"]));
    assert_eq!(group("owl").as_deref(), Some("Birds"));
    assert_eq!(group("loose"), None);
    assert_eq!(body["data"]["tags"][2]["created"], false, "cat existed");
    // A group that does not exist is not made up.
    let (status, _) = post_as(
        addr,
        "/api/tag",
        LOCAL,
        json!({"name":"newt","group":"Reptiles"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(tag_id(&state, "newt").is_none());
    // An existing tag keeps its group.
    let (_, body) = post_as(
        addr,
        "/api/tag",
        LOCAL,
        json!({"name":"fox","group":"Birds"}),
    )
    .await;
    assert_eq!(body["data"]["tags"][0]["created"], false);
    assert_eq!(group("fox").as_deref(), Some("Species"));

    // Regroup, and clear.
    let (status, body) = post_as(
        addr,
        "/api/tag/group",
        LOCAL,
        json!({"tags":[{"name":"loose","group":"Species"},{"name":"fox","group":null}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(group("loose").as_deref(), Some("Species"));
    assert_eq!(group("fox"), None);
    let (status, _) = post_as(
        addr,
        "/api/tag/group",
        LOCAL,
        json!({"name":"nonexistent","group":"Species"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Delete: empty tags go, a tag on items is refused and nothing else is deleted.
    let (status, body) = post_as(
        addr,
        "/api/tag/delete",
        LOCAL,
        json!({"names":["fox","cat","ghost"]}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("cat (1 items)"));
    assert!(
        tag_id(&state, "fox").is_some(),
        "the refusal deleted nothing"
    );
    let (status, body) = post_as(
        addr,
        "/api/tag/delete",
        LOCAL,
        json!({"names":["fox","loose","ghost"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["missing"], json!(["ghost"]));
    assert!(tag_id(&state, "fox").is_none() && tag_id(&state, "loose").is_none());

    // Forced: the tag leaves its items first, text and index included.
    let cat = tag_id(&state, "cat").unwrap();
    let before = modified_at(&state, 1);
    let (status, body) = post_as(
        addr,
        "/api/tag/delete",
        LOCAL,
        json!({"name":"cat","force":true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["deleted"][0]["items"], 1);
    assert!(tag_id(&state, "cat").is_none());
    assert_eq!(tags_text(&state, 1), "");
    assert!(modified_at(&state, 1) > before);
    assert!(state.is_index_hydrated());
    assert_eq!(index_count(&state, cat), 0);
}

#[tokio::test]
async fn tag_management_is_for_the_local_token_only() {
    let (addr, state) = tagger_daemon().await;
    for (path, body) in [
        ("/api/tag", json!({"name":"fox"})),
        ("/api/tag/group", json!({"name":"cat","group":null})),
        ("/api/tag/delete", json!({"name":"cat","force":true})),
    ] {
        let (status, _) = post_as(addr, path, PHONE, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        let response = reqwest::Client::new()
            .post(rpc_url(addr, path))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    assert!(tag_id(&state, "fox").is_none());
    assert!(tag_id(&state, "cat").is_some());
}

#[tokio::test]
async fn tag_hierarchy_create_reparent_cycle_check_and_batch_delete_keep_index_in_sync() {
    let (addr, _state) = tagger_daemon().await;

    // 1. Create a 4-level hierarchy: root -> mid -> child -> grandchild.
    let (status, body) = post_as(
        addr,
        "/api/tag",
        LOCAL,
        json!({
            "tags": [
                { "name": "root" },
                { "name": "mid", "parentId": "root" },
                { "name": "child", "parentId": "mid" },
                { "name": "grandchild", "parentId": "child" },
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let root_id = body["data"]["tags"][0]["id"].as_u64().unwrap() as u32;
    let mid_id = body["data"]["tags"][1]["id"].as_u64().unwrap() as u32;
    let child_id = body["data"]["tags"][2]["id"].as_u64().unwrap() as u32;
    let grand_id = body["data"]["tags"][3]["id"].as_u64().unwrap() as u32;
    assert_eq!(body["data"]["tags"][0]["parentId"], Value::Null);
    assert_eq!(body["data"]["tags"][1]["parentId"], json!(root_id));
    assert_eq!(body["data"]["tags"][2]["parentId"], json!(mid_id));
    assert_eq!(body["data"]["tags"][3]["parentId"], json!(child_id));

    // GET /api/tag/list exposes parentId.
    let (status, list_body) = get_authed_json(addr, "/api/tag/list", LOCAL).await;
    assert_eq!(status, StatusCode::OK, "{list_body}");
    let tags_arr = list_body["data"]["tags"].as_array().unwrap();
    let grand_entry = tags_arr
        .iter()
        .find(|t| t["name"] == "grandchild")
        .expect("grandchild in /api/tag/list");
    assert_eq!(grand_entry["parentId"], json!(child_id));

    // Tag item 1 with grandchild.
    let (status, body) = post_as(
        addr,
        "/api/item/tags",
        LOCAL,
        json!({"ids": [1], "addTags": ["grandchild"], "source": "ai:test-v1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Recursive query for root must find item 1.
    let query_hits = |dsl: &'static str| async move {
        let (status, body) =
            get_authed_json(addr, &format!("/api/item/list?dsl={dsl}"), LOCAL).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"].as_array().unwrap().len()
    };
    assert_eq!(query_hits("tag:root").await, 1);
    assert_eq!(query_hits("exact_tag:root").await, 0);

    // 2. Cycle rejection via POST /api/tag/parent (self-parent and descendant-parent).
    let (status, _) = post_as(
        addr,
        "/api/tag/parent",
        LOCAL,
        json!({"id": root_id, "parentId": root_id}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post_as(
        addr,
        "/api/tag/parent",
        LOCAL,
        json!({"id": root_id, "parentId": grand_id}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 3. Batch-delete both intermediate parents (mid + child) in one request:
    // surviving grandchild must promote directly to root, and phoenix-index must stay in sync.
    let (status, body) = post_as(
        addr,
        "/api/tag/delete",
        LOCAL,
        json!({"names": ["mid", "child"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, list_body) = get_authed_json(addr, "/api/tag/list", LOCAL).await;
    assert_eq!(status, StatusCode::OK, "{list_body}");
    let grand_after = list_body["data"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "grandchild")
        .expect("grandchild survives");
    assert_eq!(
        grand_after["parentId"],
        json!(root_id),
        "grandchild must promote to nearest surviving ancestor (root)"
    );
    // phoenix-index recursive tag bitmaps must still match item 1 under tag:root.
    assert_eq!(query_hits("tag:root").await, 1);

    // 4. Promote grandchild to root level via POST /api/tag/parent with parentId: null.
    let (status, body) = post_as(
        addr,
        "/api/tag/parent",
        LOCAL,
        json!({"id": grand_id, "parentId": null}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tags"][0]["parentId"], Value::Null);
    assert_eq!(
        query_hits("tag:root").await,
        0,
        "after promoting grandchild to root, tag:root must no longer match item 1"
    );
    assert_eq!(query_hits("tag:grandchild").await, 1);
}

#[tokio::test]
async fn library_info_advertises_the_tag_write_path() {
    let (addr, _state) = tagger_daemon().await;
    let response = reqwest::Client::new()
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(LOCAL)
        .send()
        .await
        .unwrap();
    let body: Value = response.json().await.unwrap();
    let info = &body["data"];
    assert_eq!(info["tagProvenanceVersion"], 1);
    assert_eq!(info["tagBatchVersion"], 1);
    assert_eq!(info["tagManageVersion"], 1);
    assert_eq!(info["tagWrite"]["maxBatchItems"], 10_000);
    assert_eq!(info["tagWrite"]["sourceGuard"], true);
    assert_eq!(info["tagWrite"]["suggestions"], true);
    assert_eq!(info["tagWrite"]["receipts"], true);
    assert!(info["tagWrite"]["recommendedMinGapMs"].as_u64().unwrap() >= 2_000);
}

/// 41 items with heavy sort-key ties (rating, timestamps, size, names that differ only in case),
/// a few trashed, some with confirmed tags, some with only suggested ones.
fn keyset_state() -> DaemonState {
    let state = DaemonState::open_in_memory().expect("open state");
    let names = ["alpha", "Alpha", "ALPHA", "beta", "Gamma", "gamma"];
    for id in 1..=41u32 {
        let tags: &[&str] = if id % 4 == 0 { &["Cat"] } else { &[] };
        seed_item(
            &state,
            id,
            &format!("KEYSET{id:02}"),
            names[id as usize % names.len()],
            // Uppercase on the way in: every writer stores `ext` lowercase.
            match id {
                _ if id % 5 == 0 => "PNG",
                _ if id % 7 == 0 => "jpeg",
                _ => "jpg",
            },
            tags,
            &[],
        );
    }
    sql(
        &state,
        "UPDATE items SET rating = id % 3, created_at_ms = 1000 * (id % 4),
                modified_at_ms = 1000 * (id % 5), size_bytes = 100 * (id % 2);
         UPDATE items SET trashed_at_ms = 9 WHERE id IN (3, 17, 30);
         INSERT INTO tags (id, name) VALUES (900, 'robot');
         INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
             SELECT id, 900, 1, 'ai', 1 FROM items WHERE id % 6 = 1;
         -- `tags_text` lists suggested tags too, as the real writers keep it.
         UPDATE items SET tags_text = trim(tags_text || ' robot') WHERE id % 6 = 1;",
    );
    state
}

async fn cursor_walk(addr: SocketAddr, query: &str, limit: usize) -> Vec<String> {
    let mut ids = Vec::new();
    let mut cursor = String::new();
    for _ in 0..100 {
        let (status, body) = get_json(
            addr,
            &format!("/api/item/list?{query}&limit={limit}&cursor={cursor}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        let page = ids_of(&body["data"]["items"]);
        assert!(page.len() <= limit, "{query}");
        ids.extend(page);
        match body["data"]["nextCursor"].as_str() {
            Some(next) => cursor = next.to_string(),
            None => return ids,
        }
    }
    panic!("{query}: cursor walk never ended");
}

#[tokio::test]
async fn item_list_cursor_walk_matches_offset_order_for_every_sort() {
    let addr = spawn_daemon_with(keyset_state()).await;
    let mut queries = Vec::new();
    for key in [
        "NAME",
        "CREATED",
        "MODIFIED",
        "RATING",
        "SIZE",
        "RANDOM&seed=5",
    ] {
        queries.push(format!("orderBy={key}"));
        queries.push(format!("orderBy=-{key}"));
    }
    queries.extend(
        [
            "",
            "includeTrashed=true&orderBy=-RATING",
            "untagged=true&orderBy=NAME",
            "dsl=ext%3Ajpg%20sort%3Arating",
            "dsl=tag%3Acat&orderBy=-SIZE",
            "dsl=is%3Auntagged%20sort%3Aoldest",
        ]
        .map(String::from),
    );
    for query in queries {
        let (_, all) = get_json(addr, &format!("/api/item/list?{query}&limit=2000")).await;
        let expected = ids_of(&all["data"]);
        assert!(!expected.is_empty(), "{query}");
        for limit in [1, 4, 7] {
            assert_eq!(
                cursor_walk(addr, &query, limit).await,
                expected,
                "{query} limit={limit}"
            );
        }
        // Offset paging stays exactly as it was, bare array included.
        let (_, page) = get_json(addr, &format!("/api/item/list?{query}&limit=5&offset=5")).await;
        assert_eq!(ids_of(&page["data"]), expected[5..10.min(expected.len())]);
    }
}

#[tokio::test]
async fn item_list_rating_ties_go_by_creation_time_like_the_desktop() {
    let addr = spawn_daemon_with(keyset_state()).await;
    let (_, body) = get_json(addr, "/api/item/list?orderBy=-RATING&limit=2000").await;
    let keys: Vec<(i64, i64, i64)> = body["data"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| {
            (
                item["star"].as_i64().unwrap(),
                item["btime"].as_i64().unwrap(),
                item["numericId"].as_i64().unwrap(),
            )
        })
        .collect();
    let mut sorted = keys.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(keys, sorted);
}

#[tokio::test]
async fn item_list_cursor_errors_are_bad_requests() {
    let addr = spawn_daemon_with(keyset_state()).await;
    let (_, first) = get_json(addr, "/api/item/list?orderBy=NAME&limit=3&cursor=").await;
    let next = first["data"]["nextCursor"]
        .as_str()
        .expect("next")
        .to_string();
    for query in [
        format!("orderBy=-NAME&cursor={next}"),
        format!("orderBy=SIZE&cursor={next}"),
        format!("orderBy=NAME&offset=3&cursor={next}"),
        "cursor=offset".to_string(),
        "cursor=e30".to_string(),
    ] {
        let (status, body) = get_json(addr, &format!("/api/item/list?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
    }
    let (_, random) = get_json(addr, "/api/item/list?orderBy=RANDOM&seed=3&limit=3&cursor=").await;
    let next = random["data"]["nextCursor"].as_str().expect("next");
    let (status, _) = get_json(
        addr,
        &format!("/api/item/list?orderBy=RANDOM&seed=4&cursor={next}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // The cursor carries the seed, so a later page needs no `seed` parameter.
    let (status, _) = get_json(
        addr,
        &format!("/api/item/list?orderBy=RANDOM&cursor={next}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, selected) = get_json(addr, "/api/item/list?selected=true&cursor=").await;
    assert_eq!(selected["data"], json!({"items": [], "nextCursor": null}));
}

#[tokio::test]
async fn item_list_untagged_ignores_suggested_tags_and_names_fold_case() {
    let state = keyset_state();
    sql(
        &state,
        "INSERT INTO tags (id, name) VALUES (901, 'Été'), (902, 'été'), (903, 'cat');
         INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
             VALUES (1, 901, 0, 'user', 1), (2, 902, 0, 'user', 1), (5, 903, 0, 'user', 1);",
    );
    let addr = spawn_daemon_with(state).await;
    let ids = |query: &'static str| async move {
        let (status, body) = get_json(
            addr,
            &format!("/api/item/list?{query}&limit=2000&orderBy=CREATED"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut ids = ids_of(&body["data"]);
        ids.sort();
        ids
    };
    // KEYSET07 has only a suggested tag: it is still untagged, both spellings.
    let untagged = ids("untagged=true").await;
    assert!(untagged.contains(&"KEYSET07".to_string()));
    assert!(!untagged.contains(&"KEYSET04".to_string()));
    assert_eq!(untagged, ids("dsl=is%3Auntagged").await);
    // `Cat` and `cat` are different rows; an ASCII name finds both, any case.
    let cats = ids("dsl=tag%3ACAT").await;
    assert!(cats.contains(&"KEYSET04".to_string()) && cats.contains(&"KEYSET05".to_string()));
    assert_eq!(cats, ids("dsl=tag%3Acat").await);
    // Non-ASCII names keep Unicode case folding.
    assert_eq!(
        ids("dsl=tag%3A%C3%89T%C3%89").await,
        ["KEYSET01", "KEYSET02"]
    );
    // An excluded tag that matches nothing leaves the list alone; an included one empties it.
    assert_eq!(ids("dsl=-tag%3Anope").await, ids("").await);
    assert!(ids("dsl=tag%3Anope").await.is_empty());
    // `ext:` ignores case and `jpg` finds the `jpeg` spelling too.
    let pngs = [
        "KEYSET05", "KEYSET10", "KEYSET15", "KEYSET20", "KEYSET25", "KEYSET35", "KEYSET40",
    ];
    assert_eq!(ids("dsl=ext%3APNG").await, pngs);
    let jpgs = ids("dsl=ext%3Ajpg").await;
    assert!(jpgs.contains(&"KEYSET07".to_string()));
    assert_eq!(jpgs.len() + pngs.len(), ids("").await.len());
}

// ---------------------------------------------------------------------------------------------
// HTTP compression & boot-scoped directory ETag / 304 Not Modified (Loop #26 + #35)
// ---------------------------------------------------------------------------------------------

fn decode_gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut decoder = flate2::read::GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("decode gzip");
    out
}

fn decode_brotli(bytes: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut decoder = brotli_decompressor::Decompressor::new(bytes, 4096);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("decode brotli");
    out
}

#[tokio::test]
async fn json_routes_compress_with_gzip_and_brotli_and_preserve_payload() {
    let state = DaemonState::open_in_memory().expect("in-memory state");
    for idx in 1..=60u32 {
        seed_folder(
            &state,
            idx,
            Some(&format!("FLDCMP{idx:04}")),
            &format!("Reference Collection {idx:03}"),
            (idx > 10).then_some(FolderId(((idx - 1) % 10) + 1)),
        );
    }
    for idx in 1..=40u32 {
        seed_item(
            &state,
            idx,
            &format!("ITMCMP{idx:04}"),
            &format!("render-shot-{idx:03}"),
            "png",
            &["character", "studio", "lighting"],
            &[FolderId((idx % 20) + 1)],
        );
    }
    let addr = spawn_daemon_with(state).await;
    let client = reqwest::Client::new();

    for path in [
        "/api/library/info?mobile=1",
        "/api/folder/list",
        "/api/item/list?limit=40&offset=0",
        "/api/sync/delta?limit=40",
    ] {
        // Baseline uncompressed response (no Accept-Encoding).
        let raw_resp = client
            .get(rpc_url(addr, path))
            .send()
            .await
            .expect("raw request");
        assert_eq!(raw_resp.status(), StatusCode::OK, "{path}");
        assert!(
            raw_resp.headers().get(header::CONTENT_ENCODING).is_none(),
            "{path} must stay uncompressed without Accept-Encoding"
        );
        assert!(
            raw_resp.headers().get_all(header::VARY).iter().any(|v| v
                .to_str()
                .is_ok_and(|s| s.to_ascii_lowercase().contains("accept-encoding"))),
            "{path} should advertise Vary: Accept-Encoding"
        );
        let raw_bytes = raw_resp.bytes().await.expect("raw bytes");
        let raw_json: Value = serde_json::from_slice(&raw_bytes).expect("raw json");

        // Explicit identity stays uncompressed.
        let id_resp = client
            .get(rpc_url(addr, path))
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .expect("identity request");
        assert_eq!(id_resp.status(), StatusCode::OK, "{path}");
        assert!(id_resp.headers().get(header::CONTENT_ENCODING).is_none());
        let id_json: Value = id_resp.json().await.expect("identity json");
        assert_eq!(id_json, raw_json, "{path} identity parity");

        // Gzip compression.
        let gz_resp = client
            .get(rpc_url(addr, path))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .expect("gzip request");
        assert_eq!(gz_resp.status(), StatusCode::OK, "{path}");
        assert_eq!(
            gz_resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip"),
            "{path} should return Content-Encoding: gzip"
        );
        assert!(
            gz_resp.headers().get_all(header::VARY).iter().any(|v| v
                .to_str()
                .is_ok_and(|s| s.to_ascii_lowercase().contains("accept-encoding"))),
            "{path} gzip should advertise Vary: Accept-Encoding"
        );
        let gz_bytes = gz_resp.bytes().await.expect("gzip bytes");
        assert!(
            gz_bytes.len() * 2 < raw_bytes.len(),
            "{path}: expected >50% gzip savings, got {} vs {} bytes",
            gz_bytes.len(),
            raw_bytes.len()
        );
        let gz_json: Value = serde_json::from_slice(&decode_gzip(&gz_bytes)).expect("gzip json");
        assert_eq!(gz_json, raw_json, "{path} gzip JSON schema parity");

        // Brotli compression.
        let br_resp = client
            .get(rpc_url(addr, path))
            .header(header::ACCEPT_ENCODING, "br")
            .send()
            .await
            .expect("br request");
        assert_eq!(br_resp.status(), StatusCode::OK, "{path}");
        assert_eq!(
            br_resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("br"),
            "{path} should return Content-Encoding: br"
        );
        let br_bytes = br_resp.bytes().await.expect("br bytes");
        assert!(
            br_bytes.len() * 2 < raw_bytes.len(),
            "{path}: expected >50% brotli savings, got {} vs {} bytes",
            br_bytes.len(),
            raw_bytes.len()
        );
        let br_json: Value = serde_json::from_slice(&decode_brotli(&br_bytes)).expect("br json");
        assert_eq!(br_json, raw_json, "{path} brotli JSON schema parity");
    }

    // Tiny JSON payloads (< 128 bytes) skip compression overhead.
    let health_resp = client
        .get(rpc_url(addr, "/health"))
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .send()
        .await
        .expect("health");
    assert_eq!(health_resp.status(), StatusCode::OK);
    assert!(
        health_resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_none(),
        "/health should stay below the compression size threshold"
    );
}

#[tokio::test]
async fn compression_skips_binary_media_range_files_and_postcard_rpc() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib_root = temp.path().join("media.library");
    let png_dir = lib_root.join("images").join("MEDSKIP01.info");
    let json_dir = lib_root.join("images").join("MEDSKIP02.info");
    fs::create_dir_all(&png_dir).expect("mkdir png");
    fs::create_dir_all(&json_dir).expect("mkdir json");

    // Large repetitive PNG/JPEG-like payload (>1 KiB) so it would compress if not skipped.
    let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    fake_png.extend(std::iter::repeat_n(0x42u8, 4096));
    fs::write(png_dir.join("shot_thumbnail.png"), &fake_png).expect("write thumb");
    fs::write(png_dir.join("shot.png"), &fake_png).expect("write original");

    // A user `.json` file served by `/api/item/original` carries `Accept-Ranges: bytes` and must
    // NOT be compressed so byte-range requests and Content-Length remain valid.
    let user_json = format!(r#"{{"payload":"{}"}}"#, "a".repeat(2048));
    fs::write(json_dir.join("notes.json"), &user_json).expect("write user json");

    let state = DaemonState::open_in_memory().expect("in-memory state");
    set_library_root(&state, &lib_root);
    seed_item(&state, 1, "MEDSKIP01", "shot", "png", &[], &[]);
    seed_item(&state, 2, "MEDSKIP02", "notes", "json", &[], &[]);
    let addr = spawn_daemon_with(state).await;
    let client = reqwest::Client::new();

    // 1. Thumbnail image is never compressed.
    let thumb = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=MEDSKIP01"))
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .send()
        .await
        .expect("thumbnail");
    assert_eq!(thumb.status(), StatusCode::OK);
    assert!(thumb.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(thumb.bytes().await.expect("thumb bytes").as_ref(), fake_png);

    // 2. Original image is never compressed and keeps Accept-Ranges + Content-Length.
    let orig = client
        .get(rpc_url(addr, "/api/item/original?id=MEDSKIP01"))
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .send()
        .await
        .expect("original png");
    assert_eq!(orig.status(), StatusCode::OK);
    assert!(orig.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(
        orig.headers()
            .get(header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        orig.headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some(fake_png.len().to_string().as_str())
    );
    assert_eq!(orig.bytes().await.expect("orig bytes").as_ref(), fake_png);

    // 3. Original `.json` user file is never compressed (full and Range).
    let orig_json = client
        .get(rpc_url(addr, "/api/item/original?id=MEDSKIP02"))
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .send()
        .await
        .expect("original json");
    assert_eq!(orig_json.status(), StatusCode::OK);
    assert!(orig_json.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(
        orig_json
            .headers()
            .get(header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(orig_json.text().await.expect("orig json text"), user_json);

    let partial = client
        .get(rpc_url(addr, "/api/item/original?id=MEDSKIP02"))
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .header(header::RANGE, "bytes=0-15")
        .send()
        .await
        .expect("partial json");
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert!(partial.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(
        partial.bytes().await.expect("partial bytes").as_ref(),
        &user_json.as_bytes()[..16]
    );

    // 4. `/rpc/bin` postcard binary responses are never compressed.
    let rpc_req = phoenix_protocol::RpcEnvelope {
        request_id: 7,
        payload: phoenix_protocol::RpcRequest::ListFolders,
    };
    let wire = postcard::to_allocvec(&rpc_req).expect("encode postcard");
    let rpc_resp = client
        .post(rpc_url(addr, "/rpc/bin"))
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .body(wire)
        .send()
        .await
        .expect("rpc bin");
    assert_eq!(rpc_resp.status(), StatusCode::OK);
    assert!(rpc_resp.headers().get(header::CONTENT_ENCODING).is_none());
    let rpc_bytes = rpc_resp.bytes().await.expect("rpc bytes");
    let decoded: phoenix_protocol::RpcEnvelope<phoenix_protocol::RpcResponse> =
        postcard::from_bytes(&rpc_bytes).expect("decode raw postcard");
    assert_eq!(decoded.request_id, 7);
}

#[tokio::test]
async fn directory_endpoints_emit_boot_scoped_etags_and_return_304_on_if_none_match() {
    let state = DaemonState::open_in_memory().expect("in-memory state");
    seed_folder(&state, 1, Some("FLD_ETAG_1"), "Characters", None);
    seed_item(
        &state,
        1,
        "ITM_ETAG_1",
        "hero",
        "png",
        &["featured"],
        &[FolderId(1)],
    );
    let addr = spawn_daemon_with(state).await;
    let client = reqwest::Client::new();

    let mut etags = Vec::new();
    for path in [
        "/api/library/info?mobile=1",
        "/api/library/info",
        "/api/folder/list",
    ] {
        let first = client
            .get(rpc_url(addr, path))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .expect("first request");
        assert_eq!(first.status(), StatusCode::OK, "{path}");
        let etag = first
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("ETag header")
            .to_string();
        assert!(
            etag.starts_with("W/\"") && etag.ends_with('"'),
            "{path}: expected weak ETag, got {etag}"
        );
        assert_eq!(
            first
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache"),
            "{path}"
        );
        etags.push((path, etag.clone()));

        // Matching exact weak ETag -> 304 Not Modified, empty body, no Content-Encoding.
        let hit = client
            .get(rpc_url(addr, path))
            .header(header::ACCEPT_ENCODING, "gzip, br")
            .header(header::IF_NONE_MATCH, &etag)
            .send()
            .await
            .expect("conditional hit");
        assert_eq!(hit.status(), StatusCode::NOT_MODIFIED, "{path}");
        assert_eq!(
            hit.headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok()),
            Some(etag.as_str())
        );
        assert_eq!(
            hit.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );
        assert!(hit.headers().get(header::CONTENT_ENCODING).is_none());
        assert!(hit.bytes().await.expect("304 body").is_empty());

        // Strong form (without W/), comma list, and wildcard `*` also match (RFC 9110 §13.1.2).
        let strong = etag.strip_prefix("W/").expect("weak prefix");
        for header_val in [
            strong.to_string(),
            format!("W/\"stale\", {etag}"),
            "*".to_string(),
        ] {
            let cond = client
                .get(rpc_url(addr, path))
                .header(header::IF_NONE_MATCH, &header_val)
                .send()
                .await
                .expect("weak/list/wildcard conditional");
            assert_eq!(
                cond.status(),
                StatusCode::NOT_MODIFIED,
                "{path} {header_val}"
            );
        }

        // Mismatched ETag returns full 200 OK.
        let miss = client
            .get(rpc_url(addr, path))
            .header(header::IF_NONE_MATCH, "W/\"stale-tag\"")
            .send()
            .await
            .expect("conditional miss");
        assert_eq!(miss.status(), StatusCode::OK, "{path}");
        assert!(!miss.bytes().await.expect("miss body").is_empty());
    }

    // mobile=1, mobile=0, and /api/folder/list each have distinct ETags and never collide.
    assert_ne!(etags[0].1, etags[1].1);
    assert_ne!(etags[0].1, etags[2].1);
    assert_ne!(etags[1].1, etags[2].1);
    let cross = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .header(header::IF_NONE_MATCH, &etags[1].1)
        .send()
        .await
        .expect("cross-variant");
    assert_eq!(cross.status(), StatusCode::OK);
}

#[tokio::test]
async fn directory_etag_invalidates_on_mutations_external_db_writes_config_and_restart() {
    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("library.db");
    let state = DaemonState::open_lazy(&db_path)
        .expect("open lazy")
        .with_data_dir(temp.path());
    seed_folder(&state, 1, Some("FLD_INV_1"), "Initial", None);
    seed_item(
        &state,
        1,
        "ITM_INV_1",
        "alpha",
        "png",
        &["orig"],
        &[FolderId(1)],
    );

    let token = "local-secret-token";
    let addr = spawn_router(crate::http::build_router_with_auth(
        state.clone(),
        Some(token.to_string()),
    ))
    .await;
    let client = reqwest::Client::new();

    let fetch_etag = |path: &str, inm: Option<&str>| {
        let client = client.clone();
        let url = rpc_url(addr, path);
        let inm = inm.map(str::to_string);
        async move {
            let mut req = client.get(url);
            if let Some(tag) = inm {
                req = req.header(header::IF_NONE_MATCH, tag);
            }
            let resp = req.send().await.expect("fetch");
            let status = resp.status();
            let etag = resp
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .expect("etag");
            let body: Option<Value> = if status == StatusCode::NOT_MODIFIED {
                None
            } else {
                Some(resp.json().await.expect("json"))
            };
            (status, etag, body)
        }
    };

    // Baseline.
    let (s, e1, _) = fetch_etag("/api/library/info?mobile=1", None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, f1, _) = fetch_etag("/api/folder/list", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        fetch_etag("/api/library/info?mobile=1", Some(&e1)).await.0,
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        fetch_etag("/api/folder/list", Some(&f1)).await.0,
        StatusCode::NOT_MODIFIED
    );

    // 1. Item update invalidates ETag.
    let upd = client
        .post(rpc_url(addr, "/api/item/update"))
        .bearer_auth(token)
        .json(&json!({ "id": "ITM_INV_1", "star": 5 }))
        .send()
        .await
        .expect("item update");
    assert_eq!(upd.status(), StatusCode::OK);
    let (s, e2, _) = fetch_etag("/api/library/info?mobile=1", Some(&e1)).await;
    assert_eq!(s, StatusCode::OK);
    assert_ne!(e2, e1);
    assert_eq!(
        fetch_etag("/api/library/info?mobile=1", Some(&e2)).await.0,
        StatusCode::NOT_MODIFIED
    );

    // 2. POST /api/tag (creating a tag + group) invalidates ETag.
    let tag_create = client
        .post(rpc_url(addr, "/api/tag"))
        .bearer_auth(token)
        .json(&json!({ "name": "cyberpunk", "group": "Style", "createGroup": true }))
        .send()
        .await
        .expect("tag create");
    assert_eq!(tag_create.status(), StatusCode::OK);
    let (s, e3, body) = fetch_etag("/api/library/info?mobile=1", Some(&e2)).await;
    assert_eq!(s, StatusCode::OK);
    assert_ne!(e3, e2);
    assert_eq!(body.expect("body")["data"]["totalTags"], json!(2));

    // 3. POST /api/tag/group invalidates ETag.
    let tag_group = client
        .post(rpc_url(addr, "/api/tag/group"))
        .bearer_auth(token)
        .json(&json!({ "name": "orig", "group": "Style" }))
        .send()
        .await
        .expect("tag set group");
    assert_eq!(tag_group.status(), StatusCode::OK);
    let (s, e4, _) = fetch_etag("/api/library/info?mobile=1", Some(&e3)).await;
    assert_eq!(s, StatusCode::OK);
    assert_ne!(e4, e3);

    // 4. POST /api/tag/delete invalidates ETag.
    let tag_delete = client
        .post(rpc_url(addr, "/api/tag/delete"))
        .bearer_auth(token)
        .json(&json!({ "name": "cyberpunk" }))
        .send()
        .await
        .expect("tag delete");
    assert_eq!(tag_delete.status(), StatusCode::OK);
    let (s, e5, _) = fetch_etag("/api/library/info?mobile=1", Some(&e4)).await;
    assert_eq!(s, StatusCode::OK);
    assert_ne!(e5, e4);

    // 5. External SQLite process write (simulating Suzaku Desktop editing folders/presets directly)
    //    invalidates BOTH `/api/library/info?mobile=1` and `/api/folder/list` via PRAGMA data_version.
    let (s, f_before, _) = fetch_etag("/api/folder/list", None).await;
    assert_eq!(s, StatusCode::OK);
    {
        let mut external = phoenix_db::PhoenixDb::open(&db_path).expect("external db open");
        external
            .upsert_folders_batch(&[Folder {
                id: FolderId(2),
                eagle_id: Some(EagleId("FLD_EXT_2".to_string())),
                parent_id: None,
                name: "Desktop Folder".to_string(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 9_000,
                sort_order: 1,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: None,
            }])
            .expect("external folder insert");
        external
            .conn()
            .execute(
                "INSERT INTO schema_meta (key, value) VALUES ('suzaku_smart_folders', '[{\"id\":\"sf1\"}]')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )
            .expect("external smart folder write");
    }
    let (s, e6, body) = fetch_etag("/api/library/info?mobile=1", Some(&e5)).await;
    assert_eq!(
        s,
        StatusCode::OK,
        "external SQLite write must invalidate library/info"
    );
    assert_ne!(e6, e5);
    assert_eq!(
        body.expect("body")["data"]["smartFolders"],
        json!([{ "id": "sf1" }])
    );
    let (s, f_after, f_body) = fetch_etag("/api/folder/list", Some(&f_before)).await;
    assert_eq!(
        s,
        StatusCode::OK,
        "external SQLite write must invalidate folder/list"
    );
    assert_ne!(f_after, f_before);
    assert_eq!(
        f_body.expect("folders")["data"].as_array().map(Vec::len),
        Some(2)
    );

    // 6. Updating `server.json` discovery_name invalidates `/api/library/info`.
    crate::server::ServerConfig {
        discovery_name: Some("Studio Mac".to_string()),
        ..Default::default()
    }
    .save(temp.path())
    .expect("save server.json");
    let (s, e7, body) = fetch_etag("/api/library/info?mobile=1", Some(&e6)).await;
    assert_eq!(
        s,
        StatusCode::OK,
        "server.json change must invalidate library/info"
    );
    assert_ne!(e7, e6);
    assert_eq!(
        body.expect("body")["data"]["discoveryName"],
        json!("Studio Mac")
    );

    // 7. Daemon restart (new boot_id) invalidates ETags from the prior boot even with no DB writes.
    let restarted = DaemonState::open_lazy(&db_path)
        .expect("reopen lazy")
        .with_data_dir(temp.path());
    let restarted_addr = spawn_daemon_with(restarted).await;
    let resp = client
        .get(rpc_url(restarted_addr, "/api/library/info?mobile=1"))
        .header(header::IF_NONE_MATCH, &e7)
        .send()
        .await
        .expect("restarted request");
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "prior boot's ETag must not hit 304 after daemon restart"
    );
    let e_restarted = resp
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("restarted etag");
    assert_ne!(e_restarted, e7);
}

#[tokio::test]
async fn directory_304_skips_sqlite_reader_pool_queries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("skip_queries.db");
    let state = DaemonState::open_lazy(&db_path).expect("open lazy");
    seed_folder(&state, 1, Some("FLDSKIP1"), "SkipCheck", None);
    let addr = spawn_daemon_with(state.clone()).await;
    let client = reqwest::Client::new();

    let lib_etag = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .send()
        .await
        .expect("initial lib")
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("lib etag")
        .to_string();
    let folder_etag = client
        .get(rpc_url(addr, "/api/folder/list"))
        .send()
        .await
        .expect("initial folders")
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("folder etag")
        .to_string();

    // Hold every pooled read connection so any handler that tries to run SQLite directory queries
    // would block until these guards are released.
    let reader_count = state.reader_count();
    assert!(reader_count > 0);
    let mut guards = Vec::with_capacity(reader_count);
    for _ in 0..reader_count {
        guards.push(state.read_db().expect("lock reader"));
    }

    let lib_304 = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client
            .get(rpc_url(addr, "/api/library/info?mobile=1"))
            .header(header::IF_NONE_MATCH, &lib_etag)
            .send(),
    )
    .await
    .expect("library/info 304 must not wait on reader pool")
    .expect("lib 304 response");
    assert_eq!(lib_304.status(), StatusCode::NOT_MODIFIED);

    let folder_304 = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client
            .get(rpc_url(addr, "/api/folder/list"))
            .header(header::IF_NONE_MATCH, &folder_etag)
            .send(),
    )
    .await
    .expect("folder/list 304 must not wait on reader pool")
    .expect("folder 304 response");
    assert_eq!(folder_304.status(), StatusCode::NOT_MODIFIED);

    drop(guards);
}

#[tokio::test]
async fn directory_cache_prewarm_warm_hit_coalescing_readonly_icon_and_gzip() {
    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("dir_cache.db");
    let settings_path = temp.path().join("desktop_settings.json");
    fs::write(&settings_path, r#"{ "read_only_mode": false }"#).expect("write settings");
    let state = DaemonState::open_lazy(&db_path)
        .expect("open lazy")
        .with_mcp_settings(&settings_path);
    // Seed enough folders so the serialized mobile=1 JSON exceeds DIRECTORY_GZIP_MIN_BYTES (4 KiB)
    // and populates the pre-compressed gzip cache entry.
    for id in 1..=120u32 {
        let parent = (id > 1).then_some(FolderId(1));
        seed_folder(
            &state,
            id,
            Some(&format!("FLDCACHE{id:04}")),
            &format!("Cached Folder {id:04}"),
            parent,
        );
    }
    // Give folder 1 a custom Eagle icon so we verify compact mobile=1 preserves `icon`.
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .execute(
            r#"UPDATE folders SET eagle_extra_json = '{"icon":"star"}' WHERE id = 1"#,
            [],
        )
        .expect("set folder icon");
    seed_item(
        &state,
        1,
        "ITMCACHE0001",
        "sample",
        "png",
        &["tag"],
        &[FolderId(1)],
    );

    // 1. Background pre-warm populates the cache in a single build.
    let raw_len = crate::api::prewarm_mobile_directory(&state).expect("prewarm");
    assert!(
        raw_len >= crate::state::DIRECTORY_GZIP_MIN_BYTES,
        "expected >=4 KiB mobile payload for pre-compressed gzip check, got {raw_len}"
    );
    assert_eq!(state.directory_cache.build_count(), 1);

    let addr = spawn_daemon_with(state.clone()).await;
    let client = reqwest::Client::new();

    // 2. Hold every pooled reader connection to prove warm 200 OK (gzip + br + gzip;q=NaN) does
    //    ZERO SQLite reader pool queries and zero extra directory builds.
    let reader_count = state.reader_count();
    let mut guards = Vec::with_capacity(reader_count);
    for _ in 0..reader_count {
        guards.push(state.read_db().expect("lock reader"));
    }

    let gz_resp = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client
            .get(rpc_url(addr, "/api/library/info?mobile=1"))
            .header(header::ACCEPT_ENCODING, "gzip, br")
            .send(),
    )
    .await
    .expect("warm gzip hit must not wait on reader pool")
    .expect("gz response");
    assert_eq!(gz_resp.status(), StatusCode::OK);
    assert_eq!(
        gz_resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    assert!(gz_resp.headers().get_all(header::VARY).iter().any(|v| {
        v.to_str()
            .is_ok_and(|s| s.to_ascii_lowercase().contains("accept-encoding"))
    }));
    let gz_etag = gz_resp
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("etag")
        .to_string();
    assert!(gz_etag.contains("-lib-m1-"), "etag={gz_etag}");
    let gz_bytes = gz_resp.bytes().await.expect("gz bytes");
    // Must be single-compressed valid gzip (not double-compressed by CompressionLayer).
    let decoded: Value = serde_json::from_slice(&decode_gzip(&gz_bytes)).expect("decode gzip json");
    assert_eq!(decoded["status"], json!("success"));
    assert_eq!(decoded["data"]["readOnlyMode"], json!(false));
    assert_eq!(
        decoded["data"]["folders"].as_array().map(Vec::len),
        Some(120)
    );
    assert_eq!(decoded["data"]["folders"][0]["icon"], json!("star"));
    assert!(decoded["data"].get("tagsGroups").is_none());
    assert!(decoded["data"]["folders"][0].get("children").is_none());
    assert_eq!(state.directory_cache.build_count(), 1);

    // `gzip;q=NaN` and `gzip;q=0` must be rejected by `accepts_gzip` (no gzip returned).
    for reject_hdr in ["gzip;q=0", "gzip;q=NaN"] {
        let mut hm = axum::http::HeaderMap::new();
        hm.insert(
            header::ACCEPT_ENCODING,
            axum::http::HeaderValue::from_str(reject_hdr).unwrap(),
        );
        assert!(
            !crate::api::accepts_gzip(&hm),
            "{reject_hdr} must not accept gzip"
        );
    }

    // Explicit `Accept-Encoding: br` (without gzip) still serves brotli cleanly from cached JSON.
    let br_resp = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client
            .get(rpc_url(addr, "/api/library/info?mobile=1"))
            .header(header::ACCEPT_ENCODING, "br")
            .send(),
    )
    .await
    .expect("warm br hit must not wait on reader pool")
    .expect("br response");
    assert_eq!(br_resp.status(), StatusCode::OK);
    assert_eq!(
        br_resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("br")
    );
    let br_bytes = br_resp.bytes().await.expect("br bytes");
    let br_decoded: Value = serde_json::from_slice(&decode_brotli(&br_bytes)).expect("decode br");
    assert_eq!(br_decoded, decoded);
    assert_eq!(state.directory_cache.build_count(), 1);

    // Conditional 304 still matches the warm ETag.
    let not_mod = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .header(header::ACCEPT_ENCODING, "gzip")
        .header(header::IF_NONE_MATCH, &gz_etag)
        .send()
        .await
        .expect("304");
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

    drop(guards);

    // 3. Toggling `read_only_mode` invalidates the directory cache immediately (`m1` -> `m1r`).
    fs::write(&settings_path, r#"{ "read_only_mode": true }"#).expect("enable read_only");
    let ro_resp = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .header(header::IF_NONE_MATCH, &gz_etag)
        .send()
        .await
        .expect("read-only info");
    assert_eq!(ro_resp.status(), StatusCode::OK);
    let ro_etag = ro_resp
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("ro etag")
        .to_string();
    assert!(ro_etag.contains("-lib-m1r-"), "ro_etag={ro_etag}");
    assert_ne!(ro_etag, gz_etag);
    let ro_body: Value = ro_resp.json().await.expect("ro json");
    assert_eq!(ro_body["data"]["readOnlyMode"], json!(true));
    assert_eq!(state.directory_cache.build_count(), 2);

    // 4. Single-flight coalescing: fire 6 concurrent cold `/api/folder/list` requests and verify
    //    they coalesce into ONE directory build (build_count goes from 2 -> 3).
    let mut joins = Vec::new();
    for _ in 0..6 {
        let c = client.clone();
        let url = rpc_url(addr, "/api/folder/list");
        joins.push(tokio::spawn(async move {
            let resp = c
                .get(url)
                .header(header::ACCEPT_ENCODING, "gzip")
                .send()
                .await
                .expect("concurrent folder list");
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = resp.bytes().await.expect("bytes");
            let json: Value = serde_json::from_slice(&decode_gzip(&bytes)).expect("json");
            assert_eq!(json["data"].as_array().map(Vec::len), Some(120));
            // Full `/api/folder/list` keeps `children` and `icon` for desktop/Eagle parity.
            assert!(json["data"][0].get("children").is_some());
            assert_eq!(json["data"][0]["icon"], json!("star"));
        }));
    }
    for j in joins {
        j.await.expect("join");
    }
    assert_eq!(
        state.directory_cache.build_count(),
        3,
        "6 concurrent cold /api/folder/list requests must coalesce into 1 build"
    );
}

#[tokio::test]
async fn directory_cache_never_leaks_unlocked_folders_across_sessions_or_concurrent_unlock() {
    use sha2::{Digest as _, Sha256};

    const PHONE_A: &str = "phone-a-vault-secret";
    const PHONE_B: &str = "phone-b-locked-secret";

    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("vault_cache.db");
    let state = DaemonState::open_lazy(&db_path).expect("open lazy");
    seed_folder(&state, 1, Some("PUBLIC"), "Public", None);
    seed_folder(&state, 2, Some("VAULT"), "Vault", None);
    let sha_hex = |pw: &[u8]| -> String {
        Sha256::digest(pw)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let pw1_hex = sha_hex(b"pass-one");
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .execute(
            &format!(
                r#"UPDATE folders SET eagle_extra_json = '{{"password":"{pw1_hex}"}}' WHERE id = 2"#
            ),
            [],
        )
        .expect("protect vault");
    state.bump_folder_rev();
    seed_item(&state, 1, "PUBITEM", "pub", "png", &[], &[FolderId(1)]);
    seed_item(&state, 2, "SECRETITEM", "sec", "png", &[], &[FolderId(2)]);

    // 1. Concurrent unlock TOCTOU check: unlock folder 2 for PHONE_A *mid-build* while the
    //    shared locked-view cache entry is being constructed. The cached entry must STILL
    //    serialize VAULT as strictly locked (itemCount omitted/0, coverItemId omitted, isLocked=true).
    let sid_a = DaemonState::session_id_for_token(PHONE_A);
    let state_for_hook = state.clone();
    let locked_payload =
        crate::api::build_locked_library_info_with_hook_for_test(&state, true, &move || {
            let db = state_for_hook.read_db().expect("reader");
            let snap = state_for_hook.folder_lock_snapshot(&db).expect("lock snap");
            let fp = snap.verifier_fingerprints[&FolderId(2)];
            state_for_hook.record_session_unlock(sid_a, FolderId(2), fp);
        })
        .expect("locked build");
    let locked_json: Value = serde_json::from_slice(&locked_payload.json).expect("locked json");
    let vault_in_cache = locked_json["data"]["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "VAULT")
        .expect("VAULT");
    assert_eq!(vault_in_cache["isLocked"], json!(true));
    assert!(vault_in_cache.get("itemCount").is_none());
    assert!(vault_in_cache.get("coverItemId").is_none());

    // 2. Serve via HTTP router with two distinct phone sessions.
    let router = crate::http::build_router_with_options(
        state.clone(),
        crate::http::RouterOptions {
            bearer_token: Some(PHONE_A.to_string()),
            extra_bearer_tokens: vec![PHONE_B.to_string()],
            allow_non_loopback_host: true,
            ..Default::default()
        },
    );
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();

    // PHONE_A (unlocked) sees VAULT unlocked with its item count & cover.
    let resp_a = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .bearer_auth(PHONE_A)
        .send()
        .await
        .expect("phone a");
    assert_eq!(resp_a.status(), StatusCode::OK);
    let etag_a_unlocked = resp_a
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("etag a")
        .to_string();
    let body_a: Value = resp_a.json().await.expect("json a");
    let vault_a = body_a["data"]["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "VAULT")
        .expect("VAULT a");
    assert!(vault_a.get("isLocked").is_none());
    assert_eq!(vault_a["itemCount"], json!(1));
    assert_eq!(vault_a["coverItemId"], json!("SECRETITEM"));

    // PHONE_B (locked) still gets the strictly locked view — zero leakage!
    let resp_b = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .bearer_auth(PHONE_B)
        .send()
        .await
        .expect("phone b");
    assert_eq!(resp_b.status(), StatusCode::OK);
    let body_b: Value = resp_b.json().await.expect("json b");
    let vault_b = body_b["data"]["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "VAULT")
        .expect("VAULT b");
    assert_eq!(vault_b["isLocked"], json!(true));
    assert!(vault_b.get("itemCount").is_none());
    assert!(vault_b.get("coverItemId").is_none());

    // 3. Password rotation immediately revokes PHONE_A's stale grant, returns locked VAULT,
    //    and updates the ETag so the next poll hits 304 Not Modified!
    let pw2_hex = sha_hex(b"pass-two");
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .execute(
            &format!(
                r#"UPDATE folders SET eagle_extra_json = '{{"password":"{pw2_hex}"}}' WHERE id = 2"#
            ),
            [],
        )
        .expect("rotate password");
    state.bump_folder_rev();
    state.bump_epoch();

    let resp_a_rot = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .bearer_auth(PHONE_A)
        .header(header::IF_NONE_MATCH, &etag_a_unlocked)
        .send()
        .await
        .expect("phone a after rotation");
    assert_eq!(resp_a_rot.status(), StatusCode::OK);
    let etag_a_rot = resp_a_rot
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("etag a rotated")
        .to_string();
    assert_ne!(etag_a_rot, etag_a_unlocked);
    assert!(
        etag_a_rot.ends_with("-0\""),
        "post-rotation ETag must reflect revoked unlock_bits=0, got {etag_a_rot}"
    );
    let body_a_rot: Value = resp_a_rot.json().await.expect("json a rot");
    let vault_a_rot = body_a_rot["data"]["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "VAULT")
        .expect("VAULT a rot");
    assert_eq!(vault_a_rot["isLocked"], json!(true));
    assert!(vault_a_rot.get("itemCount").is_none());
    assert!(vault_a_rot.get("coverItemId").is_none());

    let resp_a_304 = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .bearer_auth(PHONE_A)
        .header(header::IF_NONE_MATCH, &etag_a_rot)
        .send()
        .await
        .expect("phone a 304 after rotation");
    assert_eq!(resp_a_304.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn tags_query_and_dsl_tag_filter_semantics_and_cursor_parity() {
    let state = DaemonState::open_in_memory().expect("open in-memory db");
    // Seed 9 items with distinct modified_at_ms so default `-MODIFIED` order is deterministic:
    // ITEM_OTHER (8) > ITEM_CAP_COMMON (7) > ITEM_RARE_ONLY (6) > ITEM_COMMON_CAP_RARE (5)
    // > ITEM_COMMON_RARE (4) > ITEM_COMMON_ONLY (3) > ITEM_SUGGESTED (2) > ITEM_ZERO (1).
    let items: &[(u32, &str, &[&str])] = &[
        (1, "ITEM_ZERO", &[]),
        (2, "ITEM_SUGGESTED", &[]),
        (3, "ITEM_COMMON_ONLY", &["common"]),
        (4, "ITEM_COMMON_RARE", &["common", "rare", "été"]),
        (5, "ITEM_COMMON_CAP_RARE", &["common", "Rare", "Été"]),
        (6, "ITEM_RARE_ONLY", &["rare"]),
        (7, "ITEM_CAP_COMMON", &["Common", "rare"]),
        (8, "ITEM_OTHER", &["other"]),
        (9, "ITEM_TRASHED", &["common", "rare"]),
    ];
    for &(id, eagle_id, tags) in items {
        seed_item(&state, id, eagle_id, eagle_id, "jpg", tags, &[]);
        sql(
            &state,
            &format!(
                "UPDATE items SET modified_at_ms = {} WHERE id = {id}",
                i64::from(id) * 1000
            ),
        );
    }
    // Attach suggested-only tags (suggested = 1) that must never satisfy confirmed tag filters
    // and must never trigger `-tag:` exclusion.
    sql(
        &state,
        "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
         SELECT 2, id, 1, 'ai', 1 FROM tags WHERE name IN ('common', 'rare');
         INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
         SELECT 6, id, 1, 'ai', 1 FROM tags WHERE name = 'common';
         INSERT INTO tags (name) VALUES ('suggested_only');
         INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
         SELECT 2, id, 1, 'ai', 1 FROM tags WHERE name = 'suggested_only';
         UPDATE items SET trashed_at_ms = 99999 WHERE id = 9;",
    );

    let addr = spawn_daemon_with(state.clone()).await;
    let list = |query: &'static str| async move {
        let (status, body) = get_json(addr, &format!("/api/item/list?{query}")).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        ids_of(&body["data"])
    };

    let all_active = vec![
        "ITEM_OTHER",
        "ITEM_CAP_COMMON",
        "ITEM_RARE_ONLY",
        "ITEM_COMMON_CAP_RARE",
        "ITEM_COMMON_RARE",
        "ITEM_COMMON_ONLY",
        "ITEM_SUGGESTED",
        "ITEM_ZERO",
    ];

    // Exact-case single `tags=` filter (confirmed only).
    assert_eq!(
        list("tags=rare").await,
        ["ITEM_CAP_COMMON", "ITEM_RARE_ONLY", "ITEM_COMMON_RARE"]
    );
    assert_eq!(list("tags=Rare").await, ["ITEM_COMMON_CAP_RARE"]);
    assert!(list("tags=RARE").await.is_empty());
    assert!(list("tags=nonexistent").await.is_empty());
    assert!(list("tags=suggested_only").await.is_empty());
    assert_eq!(list("tags=%C3%A9t%C3%A9").await, ["ITEM_COMMON_RARE"]);
    assert_eq!(list("tags=%C3%89t%C3%A9").await, ["ITEM_COMMON_CAP_RARE"]);
    assert!(list("tags=%C3%89T%C3%89").await.is_empty());

    // Multi-tag `tags=` exact AND intersection (order-independent, confirmed only, short-circuits).
    assert_eq!(list("tags=common,rare").await, ["ITEM_COMMON_RARE"]);
    assert_eq!(list("tags=rare,common").await, ["ITEM_COMMON_RARE"]);
    assert_eq!(list("tags=common,Rare").await, ["ITEM_COMMON_CAP_RARE"]);
    assert!(list("tags=common,nonexistent").await.is_empty());
    assert!(list("tags=common,suggested_only").await.is_empty());
    assert!(list("tags=common,rare,other").await.is_empty());

    // Empty lists and duplicates in `tags=`.
    assert_eq!(list("tags=").await, all_active);
    assert_eq!(list("tags=%20,%20,").await, all_active);
    assert_eq!(
        list("tags=rare,rare").await,
        ["ITEM_CAP_COMMON", "ITEM_RARE_ONLY", "ITEM_COMMON_RARE"]
    );
    assert_eq!(
        list("tags=%20common%20,%20rare%20,%20common%20").await,
        ["ITEM_COMMON_RARE"]
    );

    // DSL `tag:` is case-insensitive (ASCII + Unicode) and confirmed-only.
    let dsl_rare = [
        "ITEM_CAP_COMMON",
        "ITEM_RARE_ONLY",
        "ITEM_COMMON_CAP_RARE",
        "ITEM_COMMON_RARE",
    ];
    assert_eq!(list("dsl=tag:rare").await, dsl_rare);
    assert_eq!(list("dsl=tag:RARE").await, dsl_rare);
    assert_eq!(list("dsl=tag:rare%20tag:RARE").await, dsl_rare);
    assert_eq!(
        list("dsl=tag:common%20tag:rare").await,
        [
            "ITEM_CAP_COMMON",
            "ITEM_COMMON_CAP_RARE",
            "ITEM_COMMON_RARE"
        ]
    );
    assert_eq!(
        list("dsl=tag:rare%20tag:common").await,
        [
            "ITEM_CAP_COMMON",
            "ITEM_COMMON_CAP_RARE",
            "ITEM_COMMON_RARE"
        ]
    );
    assert_eq!(
        list("dsl=tag:%C3%89T%C3%89").await,
        ["ITEM_COMMON_CAP_RARE", "ITEM_COMMON_RARE"]
    );
    assert!(list("dsl=tag:nonexistent").await.is_empty());
    assert!(list("dsl=tag:common%20tag:suggested_only").await.is_empty());

    // DSL `-tag:` excludes confirmed matching tags (case-insensitive), keeps 0-tag items,
    // suggested-only items, and items with unrelated tags.
    let without_common = [
        "ITEM_OTHER",
        "ITEM_RARE_ONLY",
        "ITEM_SUGGESTED",
        "ITEM_ZERO",
    ];
    assert_eq!(list("dsl=-tag:common").await, without_common);
    assert_eq!(list("dsl=-tag:COMMON").await, without_common);
    assert_eq!(list("dsl=-tag:common%20-tag:COMMON").await, without_common);
    assert_eq!(
        list("dsl=-tag:common%20-tag:nonexistent").await,
        without_common
    );
    assert_eq!(
        list("dsl=-tag:common%20-tag:rare").await,
        ["ITEM_OTHER", "ITEM_SUGGESTED", "ITEM_ZERO"]
    );
    assert_eq!(list("dsl=-tag:nonexistent").await, all_active);
    assert_eq!(
        list("dsl=-tag:%C3%89T%C3%89").await,
        [
            "ITEM_OTHER",
            "ITEM_CAP_COMMON",
            "ITEM_RARE_ONLY",
            "ITEM_COMMON_ONLY",
            "ITEM_SUGGESTED",
            "ITEM_ZERO",
        ]
    );
    assert_eq!(list("dsl=tag:rare%20-tag:common").await, ["ITEM_RARE_ONLY"]);
    assert!(list("dsl=tag:common%20-tag:common").await.is_empty());

    // Combined `dsl` + `tags=` in the same request.
    assert_eq!(
        list("dsl=tag:common&tags=rare").await,
        ["ITEM_CAP_COMMON", "ITEM_COMMON_RARE"]
    );
    assert_eq!(
        list("dsl=-tag:other&tags=rare").await,
        ["ITEM_CAP_COMMON", "ITEM_RARE_ONLY", "ITEM_COMMON_RARE"]
    );

    // Cursor pagination parity across single-tag, multi-tag, excluded-tag, and empty results.
    for query in [
        "tags=rare",
        "tags=common,rare",
        "dsl=-tag:common",
        "dsl=-tag:common%20-tag:rare",
        "dsl=tag:common%20tag:rare",
        "dsl=tag:common&tags=rare",
    ] {
        assert_eq!(
            cursor_walk(addr, query, 2).await,
            list(query).await,
            "cursor walk mismatch for {query}"
        );
    }
    let (status, empty_cursor) =
        get_json(addr, "/api/item/list?tags=nonexistent&limit=2&cursor=").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        empty_cursor["data"],
        json!({"items": [], "nextCursor": null})
    );

    // `count_matching_items` and `/api/item/update-matching` preview agree on every filter shape.
    {
        let db = state.db.lock().expect("lock db");
        for (key, value, expected) in [
            ("tags", "nonexistent", 0_u64),
            ("tags", "common,rare", 1),
            ("tags", "rare", 3),
            ("dsl", "-tag:common", 4),
            ("dsl", "tag:common tag:rare", 3),
        ] {
            let params = std::collections::HashMap::from([(key.to_string(), value.to_string())]);
            assert_eq!(
                crate::api::count_matching_items(&db, &params).expect("count"),
                expected,
                "{key}={value}"
            );
        }
    }
    for (dsl, expected_count) in [
        ("tag:nonexistent", 0),
        ("-tag:common", 4),
        ("tag:common tag:rare", 3),
    ] {
        let (status, preview) =
            post_json(addr, "/api/item/update-matching", json!({"dsl": dsl})).await;
        assert_eq!(status, StatusCode::OK, "{dsl}: {preview}");
        assert_eq!(preview["data"]["count"], expected_count, "{dsl}");
    }
}

fn star_seen(state: &DaemonState, item: u32) -> (i64, bool) {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row(
            "SELECT rating, seen FROM items WHERE id = ?1",
            [item],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read item")
}

#[tokio::test]
async fn batch_update_commits_a_uniform_edit_once_and_reports_each_item() {
    let (addr, state) = tagger_daemon().await;
    let cat = tag_id(&state, "cat").unwrap();
    let epoch = state.current_epoch();
    let (status, body) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({"ids":["EAGLE0000001","EAGLE0000002","NOPE","3"],
               "update":{"star":4,"seen":true,"addTags":["cat"]}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["requested"], 4);
    assert_eq!(data["updated"], 3);
    let results = data["results"].as_array().unwrap();
    assert_eq!(results.len(), 4, "one result per id, in request order");
    assert_eq!(results[0]["id"], "EAGLE0000001");
    assert_eq!(results[0]["updated"], true);
    assert_eq!(results[0]["tagsAdded"], json!([]), "item 1 already had cat");
    assert_eq!(results[1]["tagsAdded"], json!(["cat"]));
    assert_eq!(results[2]["id"], "NOPE");
    assert_eq!(results[2]["status"], 404);
    assert!(results[2]["error"].as_str().unwrap().contains("not found"));
    assert_eq!(results[3]["modifiedAt"], json!(modified_at(&state, 3)));
    for id in 1..=3 {
        assert_eq!(star_seen(&state, id), (4, true));
    }
    // One index publish for the whole batch, patched, not dropped.
    assert!(state.is_index_hydrated());
    assert_eq!(state.current_epoch(), epoch + 1);
    assert_eq!(index_count(&state, cat), 3);

    // Replaying the same list delta changes nothing and keeps the modification time.
    let stamp = modified_at(&state, 2);
    let (status, body) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({"ids":["EAGLE0000002"],"update":{"addTags":["cat"]}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 0);
    assert_eq!(body["data"]["results"][0]["updated"], false);
    assert_eq!(modified_at(&state, 2), stamp);
    assert_eq!(state.current_epoch(), epoch + 1);
}

#[tokio::test]
async fn batch_update_keeps_a_lazy_index_cold_until_the_first_read() {
    let data = tempfile::tempdir().unwrap();
    let state = DaemonState::open_lazy(&data.path().join("phoenix.db")).unwrap();
    seed_item(&state, 1, "EAGLE0000001", "one", "png", &[], &[]);
    seed_item(&state, 2, "EAGLE0000002", "two", "png", &[], &[]);
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let epoch = state.current_epoch();
    let body = json!({"ids":["2","missing","1","2"],"update":{"addTags":["fresh"]}});
    for updated in [2, 0] {
        let (status, reply) = post_as(addr, "/api/item/batch-update", PHONE, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["updated"], updated);
        assert_eq!(reply["data"]["results"][1]["status"], 404);
        assert_eq!(reply["data"]["results"][3]["updated"], false);
        assert!(!state.is_index_hydrated());
        assert_eq!(state.current_epoch(), epoch + 1);
    }
    assert_eq!(index_count(&state, tag_id(&state, "fresh").unwrap()), 2);
    assert!(state.is_index_hydrated());
}

#[tokio::test]
async fn batch_update_reports_failing_items_and_commits_nothing_for_them() {
    let (addr, state) = tagger_daemon().await;
    // Each id first creates and assigns a new tag, then fails on a folder that does not
    // exist. Every id fails, so nothing commits: the created tag and assignments are gone.
    let (status, body) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({"ids":["1","2"],"update":{"star":2,"addTags":["fresh"],"addFolders":["missing"]}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 0);
    assert_eq!(body["data"]["results"][0]["status"], 404);
    assert_eq!(body["data"]["results"][1]["status"], 404);
    assert_eq!(star_seen(&state, 1).0, 0);
    assert_eq!(star_seen(&state, 2).0, 0);
    assert_eq!(
        tag_id(&state, "fresh"),
        None,
        "the created tag is rolled back"
    );
    assert_eq!(tags_text(&state, 2), "");
}

#[tokio::test]
async fn batch_update_rejects_bad_shapes() {
    let (addr, _state) = tagger_daemon().await;
    let too_many: Vec<String> = (0..=crate::api::MAX_BATCH_UPDATE_ITEMS)
        .map(|n| n.to_string())
        .collect();
    for body in [
        json!({"ids":[],"update":{"seen":true}}),
        json!({"ids":too_many,"update":{"seen":true}}),
        json!({"ids":["1"]}),
        json!({"ids":["1"],"update":{"id":"2","seen":true}}),
        json!({"ids":["1"],"update":{"imageEdit":{}}}),
        json!({"ids":[{}],"update":{"seen":true}}),
        json!({"ids":["1"],"update":{"star":"x"}}),
    ] {
        let (status, reply) = post_as(addr, "/api/item/batch-update", PHONE, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body} -> {reply}");
    }
    // A phone may not claim tag provenance in a batch either.
    let (status, _) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({"ids":["1"],"update":{"addTags":["x"],"source":"ai:x"}}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn batch_update_scalar_only_runs_constant_sql_without_savepoints_or_join_rewrites() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let data = tempfile::tempdir().unwrap();
    let state = DaemonState::open_lazy(&data.path().join("phoenix.db")).unwrap();
    const N: u32 = 80;
    {
        let db = state.lock_db().unwrap();
        let conn = db.conn();
        phoenix_db::sync_tracking::ensure(conn).unwrap();
        conn.execute(
            "INSERT INTO folders (id, eagle_id, name, modified_at_ms, sort_order, pinned)
             VALUES (1, 'F1', 'Refs', 10, 0, 0)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO tags (id, name) VALUES (1, 'existing')", [])
            .unwrap();
        for id in 1..=N {
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                 VALUES (?1, ?2, ?3, 'png', 'image', 100, 100, 'existing')",
                rusqlite::params![id, format!("EAGLE{id:07}"), format!("pic-{id}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, 1, 0)",
                [id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 VALUES (?1, 1, 0, 'user', 100)",
                [id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                 VALUES (?1, 0, 128, 64, 32, 0.8, 12)",
                [id],
            )
            .unwrap();
        }
        conn.execute("DELETE FROM eagle_dirty", []).unwrap();
        conn.execute("DELETE FROM eagle_tag_edits", []).unwrap();
        conn.execute("DELETE FROM eagle_folder_edits", []).unwrap();
    }
    // Hydrate the in-memory index before running the batch so we also verify live patching.
    let _ = index_count(&state, 1);
    assert!(state.is_index_hydrated());
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    let prepared_selects = Arc::new(AtomicUsize::new(0));
    let prepared_updates = Arc::new(AtomicUsize::new(0));
    let savepoints = Arc::new(AtomicUsize::new(0));
    let touched_palettes = Arc::new(AtomicUsize::new(0));
    let touched_item_tags = Arc::new(AtomicUsize::new(0));
    let touched_item_folders = Arc::new(AtomicUsize::new(0));
    let non_item_row_writes = Arc::new(AtomicUsize::new(0));
    {
        let mut db = state.lock_db().unwrap();
        let ps = Arc::clone(&prepared_selects);
        let pu = Arc::clone(&prepared_updates);
        let sp = Arc::clone(&savepoints);
        let tp = Arc::clone(&touched_palettes);
        let tt = Arc::clone(&touched_item_tags);
        let tf = Arc::clone(&touched_item_folders);
        db.conn_mut()
            .authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                match ctx.action {
                    rusqlite::hooks::AuthAction::Select => {
                        ps.fetch_add(1, Ordering::SeqCst);
                    }
                    rusqlite::hooks::AuthAction::Update {
                        table_name: "items",
                        ..
                    } => {
                        pu.fetch_add(1, Ordering::SeqCst);
                    }
                    rusqlite::hooks::AuthAction::Savepoint { .. } => {
                        sp.fetch_add(1, Ordering::SeqCst);
                    }
                    rusqlite::hooks::AuthAction::Read { table_name, .. }
                    | rusqlite::hooks::AuthAction::Insert { table_name }
                    | rusqlite::hooks::AuthAction::Delete { table_name }
                    | rusqlite::hooks::AuthAction::Update { table_name, .. } => match table_name {
                        "item_palettes" => {
                            tp.fetch_add(1, Ordering::SeqCst);
                        }
                        "item_tags" => {
                            tt.fetch_add(1, Ordering::SeqCst);
                        }
                        "item_folders" => {
                            tf.fetch_add(1, Ordering::SeqCst);
                        }
                        _ => {}
                    },
                    _ => {}
                }
                rusqlite::hooks::Authorization::Allow
            }))
            .unwrap();
        let nrw = Arc::clone(&non_item_row_writes);
        db.conn_mut()
            .update_hook(Some(
                move |_action: rusqlite::hooks::Action, _db: &str, table: &str, _rowid: i64| {
                    if table != "items" && table != "eagle_dirty" {
                        nrw.fetch_add(1, Ordering::SeqCst);
                    }
                },
            ))
            .unwrap();
    }

    let ids: Vec<String> = (1..=N).map(|id| format!("EAGLE{id:07}")).collect();
    let (status, body) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({"ids": ids, "update": {"star": 4, "seen": true, "favourite": true}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["requested"], N);
    assert_eq!(body["data"]["updated"], N);

    // Clear hooks before reading back.
    {
        let mut db = state.lock_db().unwrap();
        db.conn_mut()
            .authorizer(
                None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
            )
            .unwrap();
        db.conn_mut()
            .update_hook(None::<fn(rusqlite::hooks::Action, &str, &str, i64)>)
            .unwrap();
    }

    assert_eq!(
        savepoints.load(Ordering::SeqCst),
        0,
        "no per-item savepoints"
    );
    assert_eq!(
        touched_palettes.load(Ordering::SeqCst),
        0,
        "palettes untouched"
    );
    assert_eq!(
        touched_item_tags.load(Ordering::SeqCst),
        0,
        "item_tags untouched"
    );
    assert_eq!(
        touched_item_folders.load(Ordering::SeqCst),
        0,
        "item_folders untouched"
    );
    assert_eq!(
        non_item_row_writes.load(Ordering::SeqCst),
        0,
        "scalar star/seen/favourite update must not rewrite FTS5 or join tables"
    );
    assert!(
        prepared_selects.load(Ordering::SeqCst) <= 8,
        "expected O(1) prepared SELECTs for {N} items, got {}",
        prepared_selects.load(Ordering::SeqCst)
    );
    // SQLite fires one `AuthAction::Update` per column touched in the prepared statement:
    // 4 requested columns (modified_at_ms, rating, favourite, seen) + 1 trigger column
    // (suzaku_edited) = 5 total, independent of batch size N = 80.
    assert_eq!(
        prepared_updates.load(Ordering::SeqCst),
        5,
        "expected a single batched UPDATE touching only 4 requested columns + suzaku_edited trigger"
    );

    // Verify DB state, sync tracking (`suzaku_edited` bit 2 for rating, `eagle_dirty`),
    // untouched join tables/palettes, and live LibraryIndex state.
    {
        let db = state.lock_db().unwrap();
        let conn = db.conn();
        let dirty_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM eagle_dirty", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dirty_count, i64::from(N));
        let tag_edits: i64 = conn
            .query_row("SELECT COUNT(*) FROM eagle_tag_edits", [], |r| r.get(0))
            .unwrap();
        let folder_edits: i64 = conn
            .query_row("SELECT COUNT(*) FROM eagle_folder_edits", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tag_edits, 0);
        assert_eq!(folder_edits, 0);
        let (rating, fav, seen, edited): (u8, bool, bool, i64) = conn
            .query_row(
                "SELECT rating, favourite, seen, suzaku_edited FROM items WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((rating, fav, seen), (4, true, true));
        assert_eq!(edited & 2, 2, "rating edit tracked in suzaku_edited");
    }
    // Verify live LibraryIndex state via OpenQuery (without rebuilding the index).
    assert!(state.is_index_hydrated());
    let query_count = |filter: phoenix_core::Filter| -> u32 {
        match state.handle_rpc(phoenix_protocol::RpcRequest::OpenQuery {
            query: phoenix_core::Query {
                filter,
                sort_key: phoenix_core::SortKey::CreatedAt,
                sort_dir: phoenix_core::SortDir::Desc,
            },
        }) {
            phoenix_protocol::RpcResponse::QueryOpened { total_count, .. } => total_count,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(
        query_count(phoenix_core::Filter {
            min_rating: Some(4),
            favourite_only: true,
            ..Default::default()
        }),
        N
    );
    assert_eq!(
        query_count(phoenix_core::Filter {
            unseen_only: true,
            ..Default::default()
        }),
        0
    );
}

#[tokio::test]
async fn batch_update_handles_folders_tags_minimal_diffs_and_locked_folders() {
    use sha2::Digest;

    let data = tempfile::tempdir().unwrap();
    let state = DaemonState::open_lazy(&data.path().join("phoenix.db")).unwrap();
    let locked_hash: String = sha2::Sha256::digest(b"secret")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let locked_extra = json!({ "password": locked_hash }).to_string();
    {
        let db = state.lock_db().unwrap();
        let conn = db.conn();
        phoenix_db::sync_tracking::ensure(conn).unwrap();
        conn.execute(
            "INSERT INTO folders (id, eagle_id, parent_id, name, modified_at_ms, sort_order, pinned)
             VALUES (1, 'F_PARENT', NULL, 'Parent', 10, 0, 0),
                    (2, 'F_CHILD_A', 1, 'ChildA', 20, 0, 0),
                    (3, 'F_CHILD_B', 1, 'ChildB', 30, 1, 0),
                    (4, 'F_DUP_1', NULL, 'DupName', 40, 2, 0),
                    (5, 'F_DUP_2', NULL, 'DupName', 50, 3, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, eagle_id, parent_id, name, modified_at_ms, sort_order, pinned, eagle_extra_json)
             VALUES (6, 'F_VAULT', NULL, 'Vault', 60, 4, 0, ?1)",
            [&locked_extra],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tags (id, name) VALUES (1, 'Keep'), (2, 'Drop')",
            [],
        )
        .unwrap();
        for id in 1..=3u32 {
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                 VALUES (?1, ?2, ?3, 'png', 'image', 100, 100, 'Drop Keep')",
                rusqlite::params![id, format!("IT{id:05}"), format!("item-{id}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 VALUES (?1, 1, 0, 'user', 100), (?1, 2, 1, 'ai:test', 100)",
                [id],
            )
            .unwrap();
        }
        // Item 1 in ChildA, item 2 in ChildA, item 3 in locked Vault.
        conn.execute(
            "INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 2, 0), (2, 2, 0), (3, 6, 0)",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM eagle_folder_edits", []).unwrap();
        conn.execute("DELETE FROM eagle_tag_edits", []).unwrap();
    }
    let _ = index_count(&state, 1);
    assert!(state.is_index_hydrated());
    let query_count = |filter: phoenix_core::Filter| -> u32 {
        match state.handle_rpc(phoenix_protocol::RpcRequest::OpenQuery {
            query: phoenix_core::Query {
                filter,
                sort_key: phoenix_core::SortKey::CreatedAt,
                sort_dir: phoenix_core::SortDir::Desc,
            },
        }) {
            phoenix_protocol::RpcResponse::QueryOpened { total_count, .. } => total_count,
            other => panic!("{other:?}"),
        }
    };
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. Add ChildB by case-insensitive name + remove Drop (case-insensitive) + add NewTag.
    // Item 3 is locked (403); missing id is 404; items 1 & 2 succeed without rewriting ChildA!
    let (status, body) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({
            "ids": ["IT00001", "IT00003", "NOPE", "2"],
            "update": {
                "addFolders": ["childb"],
                "removeTags": ["drop"],
                "addTags": ["NewTag"],
                "annotation": "batch note",
                "url": "https://example.com/a"
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 2);
    let results = body["data"]["results"].as_array().unwrap();
    assert_eq!(results[0]["updated"], true);
    assert_eq!(results[0]["tagsAdded"], json!(["NewTag"]));
    assert_eq!(results[1]["status"], 403);
    assert_eq!(results[2]["status"], 404);
    assert_eq!(results[3]["updated"], true);

    // Check minimal folder diff in eagle_folder_edits: ONLY folder 3 (added=1), NEVER folder 2!
    {
        let db = state.lock_db().unwrap();
        let conn = db.conn();
        let folder_edits: Vec<(u32, u32, i64)> = conn
            .prepare("SELECT item_id, folder_id, added FROM eagle_folder_edits ORDER BY item_id, folder_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(folder_edits, vec![(1, 3, 1), (2, 3, 1)]);
        // FTS5 sees the updated annotation and tags_text.
        let fts_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH '\"batch note\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_hits, 2);
    }
    assert_eq!(tags_text(&state, 1), "Keep NewTag");
    assert_eq!(tags_text(&state, 3), "Drop Keep", "locked item untouched");
    // LibraryIndex reflects both direct (ChildB) and recursive (Parent) folder membership.
    assert_eq!(
        query_count(phoenix_core::Filter {
            folder_id: Some(phoenix_core::FolderId(3)),
            include_subfolders: false,
            ..Default::default()
        }),
        2
    );
    assert_eq!(
        query_count(phoenix_core::Filter {
            folder_id: Some(phoenix_core::FolderId(1)),
            include_subfolders: true,
            ..Default::default()
        }),
        2
    );

    // 2. Trying to move an unlocked item into a locked folder returns 403 and creates NO orphan tag.
    let (status, body) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({
            "ids": ["1"],
            "update": { "addFolders": ["F_VAULT"], "addTags": ["NeverCreated"] }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 0);
    assert_eq!(body["data"]["results"][0]["status"], 403);
    assert_eq!(tag_id(&state, "NeverCreated"), None);

    // 3. Ambiguous folder name returns 400 per item without creating tags.
    let (status, body) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({
            "ids": ["1", "2"],
            "update": { "addFolders": ["dupname"], "addTags": ["AlsoNeverCreated"] }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 0);
    assert_eq!(body["data"]["results"][0]["status"], 400);
    assert_eq!(body["data"]["results"][1]["status"], 400);
    assert_eq!(tag_id(&state, "AlsoNeverCreated"), None);

    // 4. Clearing tags (`tags: []`) and replacing folders (`folders: ["F_CHILD_B"]`) updates DB & index.
    let (status, body) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({
            "ids": ["1"],
            "update": { "tags": [], "folders": ["F_CHILD_B"], "trash": true }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 1);
    assert_eq!(tags_text(&state, 1), "");
    assert_eq!(
        query_count(phoenix_core::Filter {
            folder_id: Some(phoenix_core::FolderId(2)),
            include_subfolders: false,
            include_trashed: true,
            ..Default::default()
        }),
        1,
        "only item 2 remains in ChildA"
    );
    assert_eq!(
        query_count(phoenix_core::Filter {
            folder_id: Some(phoenix_core::FolderId(3)),
            include_subfolders: false,
            include_trashed: true,
            ..Default::default()
        }),
        2
    );
    assert_eq!(
        query_count(phoenix_core::Filter {
            include_trashed: false,
            ..Default::default()
        }),
        1,
        "item 1 is trashed and item 3 is in locked Vault, so 1 active unlocked item remains"
    );
    assert_eq!(
        query_count(phoenix_core::Filter {
            include_trashed: true,
            ..Default::default()
        }),
        2,
        "2 unlocked items exist (item 3 stays hidden in locked Vault)"
    );
    assert_eq!(
        query_count(phoenix_core::Filter {
            tags: vec![phoenix_core::TagPredicate::Untagged],
            include_trashed: true,
            ..Default::default()
        }),
        1
    );
}

// ── Eagle-compatible capture routes ─────────────────────────────────────────────────────────

/// A local web server for the capture tests: `/a/photo.png` (a PNG), `/page` (HTML),
/// `/redirect` (to the PNG), `/needs-referer.png` (a PNG only with the expected `Referer`) and
/// 404 for everything else.
async fn spawn_file_server(png: Vec<u8>) -> SocketAddr {
    use axum::response::IntoResponse;
    use axum::routing::get;
    let photo = png.clone();
    let guarded = png;
    let router = axum::Router::new()
        .route(
            "/a/photo.png",
            get(move || {
                let photo = photo.clone();
                async move { ([(header::CONTENT_TYPE, "image/png")], photo).into_response() }
            }),
        )
        .route(
            "/page",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    "<html>sign in</html>",
                )
                    .into_response()
            }),
        )
        .route(
            "/redirect",
            get(|| async {
                (StatusCode::FOUND, [(header::LOCATION, "/a/photo.png")], "").into_response()
            }),
        )
        // Redirects into the local network, by literal address and by a name resolving there.
        .route(
            "/to-literal",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "http://10.0.0.1/a.png")],
                    "",
                )
                    .into_response()
            }),
        )
        .route(
            "/to-localhost",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "http://localhost:9/a.png")],
                    "",
                )
                    .into_response()
            }),
        )
        .route(
            "/needs-referer.png",
            get(move |headers: axum::http::HeaderMap| {
                let guarded = guarded.clone();
                async move {
                    if headers.get(header::REFERER).and_then(|v| v.to_str().ok())
                        == Some("https://dribbble.com/")
                    {
                        ([(header::CONTENT_TYPE, "image/png")], guarded).into_response()
                    } else {
                        StatusCode::FORBIDDEN.into_response()
                    }
                }
            }),
        );
    spawn_router(router).await
}

fn capture_state(data: &FsPath) -> DaemonState {
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data)
        .allow_private_capture_targets();
    seed_folder(&state, 1, Some("FOLDERAAAA"), "Inbox", None);
    state
}

#[tokio::test]
async fn add_from_url_downloads_and_keeps_the_source_page() {
    let data = tempfile::tempdir().expect("data dir");
    let png = png_bytes(32, 16);
    let files = spawn_file_server(png.clone()).await;
    let state = capture_state(data.path());
    let addr = spawn_daemon_with(state.clone()).await;

    let (status, body) = post_json(
        addr,
        "/api/item/addFromURL",
        json!({
            "url": format!("http://{files}/needs-referer.png"),
            "name": "Work",
            "website": "https://dribbble.com/shots/12020761-Work",
            "tags": ["Illustration", "Design"],
            "star": 4,
            "annotation": "found it",
            "modificationTime": 1_591_325_171_766_i64,
            "folderId": "FOLDERAAAA",
            "headers": { "referer": "https://dribbble.com/", "host": "ignored.example" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = &body["data"];
    assert_eq!(item["duplicate"], json!(false));
    assert_eq!(item["name"], json!("Work"));
    assert_eq!(item["ext"], json!("png"));
    assert_eq!(
        (item["width"].clone(), item["height"].clone()),
        (json!(32), json!(16))
    );
    assert_eq!(
        item["url"],
        json!("https://dribbble.com/shots/12020761-Work")
    );
    assert_eq!(item["star"], json!(4));
    assert_eq!(item["annotation"], json!("found it"));
    assert_eq!(item["btime"], json!(1_591_325_171_766_i64));
    assert_eq!(item["folders"], json!(["FOLDERAAAA"]));
    let mut tags: Vec<&str> = item["tags"]
        .as_array()
        .expect("tags")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    tags.sort();
    assert_eq!(tags, ["Design", "Illustration"]);
    let id = item["id"].as_str().expect("id");
    let stored = data
        .path()
        .join("uploads")
        .join(format!("{id}.info"))
        .join("Work.png");
    assert_eq!(fs::read(stored).expect("stored file"), png);

    // Without a `website` the file's own address is the source; redirects are followed, and
    // the same content again is the existing item.
    let (status, body) = post_json(
        addr,
        "/api/item/addFromURL",
        json!({ "url": format!("http://{files}/redirect"), "name": "Again" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["duplicate"], json!(true));
    assert_eq!(body["data"]["id"], json!(id));

    // A base64 `data:` URL is decoded, not fetched, and never stored as the source.
    let other = png_bytes(8, 8);
    let data_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&other)
    );
    let (status, body) = post_json(
        addr,
        "/api/item/addFromURL",
        json!({ "url": data_url, "name": "Inline" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["url"], json!(""));
    assert_eq!(body["data"]["ext"], json!("png"));
}

#[tokio::test]
async fn add_from_url_refuses_bad_schemes_pages_and_oversized_files() {
    let data = tempfile::tempdir().expect("data dir");
    let files = spawn_file_server(png_bytes(64, 64)).await;
    let state = capture_state(data.path()).with_capture_limit(64);
    let addr = spawn_daemon_with(state.clone()).await;
    let capture = |url: String| {
        post_json(
            addr,
            "/api/item/addFromURL",
            json!({ "url": url, "name": "x" }),
        )
    };

    for url in ["file:///etc/passwd", "ftp://example.com/a.png", "not a url"] {
        let (status, body) = capture(url.to_string()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}: {body}");
    }
    let (status, body) = capture(format!("http://{files}/page")).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
    let (status, body) = capture(format!("http://{files}/missing.png")).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    let (status, body) = capture(format!("http://{files}/a/photo.png")).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    let (status, body) = post_json(addr, "/api/item/addFromURL", json!({ "name": "x" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = post_json(
        addr,
        "/api/item/addFromURL",
        json!({ "url": format!("http://{files}/a/photo.png"), "star": 9 }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Nothing was stored.
    let count: i64 = state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
        .expect("count");
    assert_eq!(count, 0);
}

#[tokio::test]
async fn add_from_url_never_connects_to_private_addresses() {
    let data = tempfile::tempdir().expect("data dir");
    let files = spawn_file_server(png_bytes(8, 8)).await;
    // The real policy: public addresses only.
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state).await;
    let port = files.port();
    for url in [
        format!("http://127.0.0.1:{port}/a/photo.png"),
        format!("http://[::1]:{port}/a/photo.png"),
        // Resolves to loopback: refused after DNS resolution.
        format!("http://localhost:{port}/a/photo.png"),
        "http://169.254.169.254/latest/meta-data/".to_string(),
        "http://10.0.0.1/a.png".to_string(),
    ] {
        let (status, body) = post_json(
            addr,
            "/api/item/addFromURL",
            json!({ "url": url, "name": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{url}: {body}");
    }
}

#[tokio::test]
async fn add_from_urls_reports_each_item_and_applies_the_batch_folder() {
    let data = tempfile::tempdir().expect("data dir");
    let files = spawn_file_server(png_bytes(24, 24)).await;
    let state = capture_state(data.path());
    let addr = spawn_daemon_with(state).await;

    let (status, body) = post_json(
        addr,
        "/api/item/addFromURLs",
        json!({
            "items": [
                { "url": format!("http://{files}/a/photo.png"), "name": "Good",
                  "website": "https://example.com/post/1", "tags": ["one"] },
                { "url": format!("http://{files}/missing.png"), "name": "Missing" },
                { "url": "file:///etc/hosts", "name": "Local" },
            ],
            "folderId": "FOLDERAAAA"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results = body["data"].as_array().expect("results");
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["status"], json!("success"));
    assert_eq!(results[0]["data"]["folders"], json!(["FOLDERAAAA"]));
    assert_eq!(
        results[0]["data"]["url"],
        json!("https://example.com/post/1")
    );
    assert_eq!(results[1]["status"], json!("error"));
    assert_eq!(results[1]["index"], json!(1));
    assert_eq!(results[2]["status"], json!("error"));

    let (status, body) = post_json(addr, "/api/item/addFromURLs", json!({ "items": [] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = post_json(addr, "/api/item/addFromURLs", json!({ "url": "x" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn add_from_path_is_only_for_trusted_local_callers() {
    let data = tempfile::tempdir().expect("data dir");
    let scratch = tempfile::tempdir().expect("scratch");
    let png = png_bytes(20, 10);
    let source = scratch.path().join("アルトリア.png");
    fs::write(&source, &png).expect("write source");
    let second = scratch.path().join("second.png");
    fs::write(&second, png_bytes(10, 20)).expect("write second");
    let state = capture_state(data.path());
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let path_body = json!({
        "path": source.to_string_lossy(),
        "name": "Artoria",
        "website": "https://www.pixiv.net/artworks/83585181",
        "tags": ["FGO"],
        "annotation": "note",
        "folderId": "FOLDERAAAA"
    });

    // A paired phone (mobile token) may not read files of this computer.
    let (status, body) = post_json_with_token(
        addr,
        "/api/item/addFromPath",
        "mobile-token",
        path_body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = post_json(addr, "/api/item/addFromPath", path_body.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) =
        post_json_with_token(addr, "/api/item/addFromPath", "rpc-token", path_body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = &body["data"];
    assert_eq!(item["name"], json!("Artoria"));
    assert_eq!(item["ext"], json!("png"));
    assert_eq!(
        item["url"],
        json!("https://www.pixiv.net/artworks/83585181")
    );
    assert_eq!(item["folders"], json!(["FOLDERAAAA"]));
    let id = item["id"].as_str().expect("id");
    let stored = data
        .path()
        .join("uploads")
        .join(format!("{id}.info"))
        .join("Artoria.png");
    assert_eq!(fs::read(stored).expect("stored"), png);
    // The source file is copied, never moved, and the staging copy is gone.
    assert!(source.exists());
    let staging: Vec<_> = fs::read_dir(data.path().join("staging"))
        .expect("staging")
        .flatten()
        .collect();
    assert!(staging.is_empty(), "{staging:?}");

    let (status, body) = post_json_with_token(
        addr,
        "/api/item/addFromPaths",
        "rpc-token",
        json!({
            "items": [
                { "path": second.to_string_lossy(), "name": "Second" },
                { "path": "relative/file.png", "name": "Relative" },
                { "path": scratch.path().join("nope.png").to_string_lossy(), "name": "Nope" },
                { "path": scratch.path().to_string_lossy(), "name": "Dir" },
            ],
            "folderId": "FOLDERAAAA"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results = body["data"].as_array().expect("results");
    let statuses: Vec<&str> = results
        .iter()
        .map(|r| r["status"].as_str().expect("status"))
        .collect();
    assert_eq!(statuses, ["success", "error", "error", "error"]);
    assert_eq!(results[0]["data"]["folders"], json!(["FOLDERAAAA"]));
    let (status, _) = post_json_with_token(
        addr,
        "/api/item/addFromPaths",
        "mobile-token",
        json!({ "items": [{ "path": second.to_string_lossy() }] }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn add_bookmark_stores_an_internet_shortcut_with_its_thumbnail() {
    let data = tempfile::tempdir().expect("data dir");
    let state = capture_state(data.path());
    let addr = spawn_daemon_with(state).await;
    let thumb = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png_bytes(30, 20))
    );
    let (status, body) = post_json(
        addr,
        "/api/item/addBookmark",
        json!({
            "url": "https://www.pixiv.net/artworks/83585181",
            "name": "Artoria",
            "tags": ["FGO"],
            "base64": thumb,
            "modificationTime": 1_600_000_000_000_i64,
            "folderId": "FOLDERAAAA"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = &body["data"];
    assert_eq!(item["ext"], json!("url"));
    assert_eq!(
        item["url"],
        json!("https://www.pixiv.net/artworks/83585181")
    );
    assert_eq!(
        (item["width"].clone(), item["height"].clone()),
        (json!(30), json!(20))
    );
    assert_eq!(item["btime"], json!(1_600_000_000_000_i64));
    let id = item["id"].as_str().expect("id");
    let info = data.path().join("uploads").join(format!("{id}.info"));
    let shortcut = fs::read_to_string(info.join("Artoria.url")).expect("shortcut");
    assert!(
        shortcut.contains("URL=https://www.pixiv.net/artworks/83585181"),
        "{shortcut}"
    );
    assert!(
        info.join("Artoria_thumbnail.jpg").exists() || info.join("Artoria_thumbnail.png").exists()
    );

    for bad in [
        json!({ "url": "javascript:alert(1)", "name": "x" }),
        json!({ "name": "x" }),
        json!({ "url": "https://example.com", "base64": "%%%" }),
    ] {
        let (status, body) = post_json(addr, "/api/item/addBookmark", bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}

#[tokio::test]
async fn upload_keeps_the_source_url() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state).await;
    let (status, body) = post_json(
        addr,
        "/api/item/upload",
        json!({
            "filename": "shot.png",
            "url": " https://example.com/gallery/7 ",
            "dataBase64": base64::engine::general_purpose::STANDARD.encode(png_bytes(12, 12)),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["url"], json!("https://example.com/gallery/7"));
    let (_, info) = get_json(
        addr,
        &format!(
            "/api/item/info?id={}",
            body["data"]["id"].as_str().expect("id")
        ),
    )
    .await;
    assert_eq!(info["data"]["url"], json!("https://example.com/gallery/7"));

    let (status, body) = post_json(
        addr,
        "/api/item/upload",
        json!({
            "filename": "other.png",
            "url": 5,
            "dataBase64": base64::engine::general_purpose::STANDARD.encode(png_bytes(13, 12)),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn add_from_url_refuses_redirects_into_the_local_network() {
    let data = tempfile::tempdir().expect("data dir");
    let files = spawn_file_server(png_bytes(8, 8)).await;
    // The real policy, except that the test server's own loopback address may be the first hop.
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path())
        .trust_first_capture_hop();
    let addr = spawn_daemon_with(state).await;
    for path in ["/to-literal", "/to-localhost"] {
        let (status, body) = post_json(
            addr,
            "/api/item/addFromURL",
            json!({ "url": format!("http://{files}{path}"), "name": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
    }
    // A plain fetch from the trusted first hop still works, so the refusals above are the
    // redirect check.
    let (status, body) = post_json(
        addr,
        "/api/item/addFromURL",
        json!({ "url": format!("http://{files}/a/photo.png"), "name": "x" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn add_from_url_answers_non_ascii_urls_without_panicking() {
    let data = tempfile::tempdir().expect("data dir");
    let state = capture_state(data.path());
    let addr = spawn_daemon_with(state).await;
    for url in ["abcdé", "é", "dat\u{e9}:", "データ:image/png;base64,AAAA"] {
        let (status, body) = post_json(
            addr,
            "/api/item/addFromURL",
            json!({ "url": url, "name": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}: {body}");
    }
    let (status, body) = post_json(
        addr,
        "/api/item/addFromURLs",
        json!({ "items": [{ "url": "abcdé", "name": "x" }, { "url": "日本語" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results = body["data"].as_array().expect("results");
    assert!(
        results.iter().all(|r| r["status"] == json!("error")),
        "{body}"
    );
}

#[tokio::test]
async fn streamed_uploads_keep_the_source_url() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let addr = spawn_daemon_with(state).await;
    let png = png_bytes(9, 9);
    let response = reqwest::Client::new()
        .post(rpc_url(
            addr,
            "/api/item/upload/stream?filename=s.png&url=https%3A%2F%2Fexample.com%2Fpost%2F9",
        ))
        .body(png)
        .send()
        .await
        .expect("stream");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["data"]["url"], json!("https://example.com/post/9"));
}

#[tokio::test]
async fn comments_crud_over_http_is_undoable_and_shows_in_item_info() {
    let state = tree_state();
    let addr = spawn_daemon_with(state.clone()).await;

    // An item note, a region (Eagle's pixel rectangle) and a timestamp.
    let (status, note) = post_json(
        addr,
        "/api/item/comment/add",
        json!({ "itemId": "ITEMROOT", "annotation": "whole item" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{note}");
    assert_eq!(note["data"]["comment"]["kind"], "item");
    let (status, region) = post_json(
        addr,
        "/api/item/comment/add",
        json!({ "itemId": 1, "annotation": "左の袖", "x": 10, "y": 20, "width": 30, "height": 40 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{region}");
    let region_id = region["data"]["comment"]["id"]
        .as_str()
        .expect("id")
        .to_string();
    assert_eq!(region["data"]["comment"]["kind"], "region");
    assert_eq!(region["data"]["comment"]["width"], 30);
    let (status, time) = post_json(
        addr,
        "/api/item/comment/add",
        json!({ "itemId": 1, "annotation": "drop", "duration": 12.5 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{time}");
    assert_eq!(time["data"]["comment"]["duration"], 12.5);

    // Bad input is refused without writing.
    for bad in [
        json!({ "itemId": 1, "annotation": "half", "x": 1, "y": 2 }),
        json!({ "itemId": 1, "annotation": "neg", "duration": -1 }),
        json!({ "itemId": 1, "annotation": "both", "x": 1, "y": 1, "width": 1, "height": 1, "duration": 1 }),
        json!({ "itemId": 1 }),
    ] {
        let (status, body) = post_json(addr, "/api/item/comment/add", bad.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    let (status, _) = post_json(
        addr,
        "/api/item/comment/add",
        json!({ "itemId": "NOPE", "annotation": "x" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, listed) = get_json(addr, "/api/item/comments?id=1").await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let kinds: Vec<&str> = listed["data"]["comments"]
        .as_array()
        .expect("comments")
        .iter()
        .map(|c| c["kind"].as_str().expect("kind"))
        .collect();
    assert_eq!(kinds, ["item", "region", "time"]);

    // Update keeps what it leaves out; then undo restores the old text.
    let (status, updated) = post_json(
        addr,
        "/api/item/comment/update",
        json!({ "itemId": 1, "commentId": region_id, "annotation": "右の袖" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["comment"]["annotation"], "右の袖");
    assert_eq!(updated["data"]["comment"]["x"], 10);
    let change_set = updated["data"]["changeSetId"].clone();
    let (status, body) = post_json(
        addr,
        "/api/changeset/undo",
        json!({ "changeSetId": change_set }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, info) = get_json(addr, "/api/item/info?id=1").await;
    let comments = info["data"]["comments"]
        .as_array()
        .expect("comments in info");
    assert_eq!(comments.len(), 3);
    assert_eq!(comments[1]["annotation"], "左の袖");

    // Remove, then undo brings it back.
    let (status, removed) = post_json(
        addr,
        "/api/item/comment/remove",
        json!({ "itemId": 1, "commentId": region_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    let (_, listed) = get_json(addr, "/api/item/comments?id=1").await;
    assert_eq!(listed["data"]["comments"].as_array().map(Vec::len), Some(2));
    let (status, missing) = post_json(
        addr,
        "/api/item/comment/remove",
        json!({ "itemId": 1, "commentId": region_id }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    let (status, body) = post_json(
        addr,
        "/api/changeset/undo",
        json!({ "changeSetId": removed["data"]["changeSetId"].clone() }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, listed) = get_json(addr, "/api/item/comments?id=1").await;
    assert_eq!(listed["data"]["comments"].as_array().map(Vec::len), Some(3));

    // Comment text is searchable from the item list, and item/delta payloads expose commentCount.
    let (status, found) =
        get_json(addr, "/api/item/list?keyword=%E5%B7%A6%E3%81%AE%E8%A2%96").await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(ids_of(&found["data"]), ["ITEMROOT"]);
    assert_eq!(found["data"][0]["commentCount"], json!(3));

    let (status, delta) = get_json(addr, "/api/sync/delta?since=0").await;
    assert_eq!(status, StatusCode::OK, "{delta}");
    let root_delta = delta["data"]["items"]
        .as_array()
        .expect("delta items")
        .iter()
        .find(|item| item["id"] == "ITEMROOT")
        .expect("ITEMROOT in delta");
    assert_eq!(root_delta["commentCount"], json!(3));

    // Conditional GET /api/item/comments emits weak ETag, serves 304 on match, and changes on edit.
    let http = reqwest::Client::new();
    let first = http
        .get(rpc_url(addr, "/api/item/comments?id=1"))
        .send()
        .await
        .expect("comments first get");
    assert_eq!(first.status(), StatusCode::OK);
    let etag1 = first
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("comments etag")
        .to_string();
    assert!(etag1.starts_with("W/\"comments-1-"), "got {etag1}");

    let not_modified = http
        .get(rpc_url(addr, "/api/item/comments?id=1"))
        .header(header::IF_NONE_MATCH, &etag1)
        .send()
        .await
        .expect("comments conditional get");
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);

    let (status, _) = post_json(
        addr,
        "/api/item/comment/add",
        json!({ "itemId": 1, "annotation": "etag invalidation check" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let after_edit = http
        .get(rpc_url(addr, "/api/item/comments?id=1"))
        .header(header::IF_NONE_MATCH, &etag1)
        .send()
        .await
        .expect("comments after edit");
    assert_eq!(after_edit.status(), StatusCode::OK);
    let etag2 = after_edit
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("updated comments etag");
    assert_ne!(etag1, etag2);
}

#[tokio::test]
async fn pdf_info_page_bounds_and_audio_original_mime_types() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());

    // Minimal valid 2-page PDF header/tree for pure-Rust `inspect_pdf_page_count`.
    let pdf_bytes = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
                      2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
                      3 0 obj << /Type /Page /Parent 2 0 R >> endobj\n\
                      4 0 obj << /Type /Page /Parent 2 0 R >> endobj\n%%EOF\n";
    let pdf_dir = data.path().join("uploads").join("EAGLEPDF0001.info");
    fs::create_dir_all(&pdf_dir).expect("pdf dir");
    fs::write(pdf_dir.join("manual.pdf"), pdf_bytes).expect("write pdf");
    seed_item(&state, 1, "EAGLEPDF0001", "manual", "pdf", &[], &[]);

    for (idx, (ext, eagle_id)) in [
        ("aac", "EAGLEAAC0001"),
        ("opus", "EAGLEOPS0001"),
        ("wma", "EAGLEWMA0001"),
    ]
    .iter()
    .enumerate()
    {
        let dir = data.path().join("uploads").join(format!("{eagle_id}.info"));
        fs::create_dir_all(&dir).expect("audio dir");
        fs::write(dir.join(format!("track.{ext}")), b"audio-bytes").expect("write audio");
        seed_item(&state, (idx + 2) as u32, eagle_id, "track", ext, &[], &[]);
    }

    let addr = spawn_daemon_with(state).await;

    let (status, info) = get_json(addr, "/api/item/pdf-info?id=EAGLEPDF0001").await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["data"]["pageCount"], json!(2));

    // Missing id or non-PDF item returns 400; missing item returns 404; out-of-range page returns 400.
    assert_eq!(
        get_json(addr, "/api/item/pdf-info").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get_json(addr, "/api/item/pdf-info?id=EAGLEAAC0001").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get_json(addr, "/api/item/pdf-info?id=NOPE").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_json(addr, "/api/item/pdf-page?id=EAGLEPDF0001&page=0")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get_json(addr, "/api/item/pdf-page?id=EAGLEPDF0001&page=10001")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    for (eagle_id, expected_mime) in [
        ("EAGLEAAC0001", "audio/aac"),
        ("EAGLEOPS0001", "audio/ogg"),
        ("EAGLEWMA0001", "audio/x-ms-wma"),
    ] {
        let resp = reqwest::get(rpc_url(addr, &format!("/api/item/original?id={eagle_id}")))
            .await
            .expect("original audio");
        assert_eq!(resp.status(), StatusCode::OK, "{eagle_id}");
        assert_eq!(
            header_text(&resp, "content-type"),
            expected_mime,
            "{eagle_id}"
        );
    }
}

#[tokio::test]
async fn svg_and_svgz_without_sidecars_rasterize_on_demand_with_etag() {
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write as _;

    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());

    let xmlns = concat!("http", ":", "//", "www.w3.org/2000/svg");
    let svg_xml = format!(
        "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"16\" viewBox=\"0 0 32 16\">\
           <rect width=\"32\" height=\"16\" fill=\"rgb(20,180,90)\"/>\
         </svg>"
    )
    .into_bytes();
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&svg_xml).expect("write svgz");
    let svgz_bytes = gz.finish().expect("finish svgz");

    let svg_dir = data.path().join("uploads").join("VECSVG0001.info");
    fs::create_dir_all(&svg_dir).expect("svg dir");
    fs::write(svg_dir.join("badge.svg"), &svg_xml).expect("write svg");
    seed_item(&state, 1, "VECSVG0001", "badge", "svg", &[], &[]);

    let svgz_dir = data.path().join("uploads").join("VECSVGZ001.info");
    fs::create_dir_all(&svgz_dir).expect("svgz dir");
    fs::write(svgz_dir.join("compressed.svgz"), &svgz_bytes).expect("write svgz");
    seed_item(&state, 2, "VECSVGZ001", "compressed", "svgz", &[], &[]);

    let addr = spawn_daemon_with(state.clone()).await;
    let client = reqwest::Client::new();

    for eagle_id in ["VECSVG0001", "VECSVGZ001"] {
        let url = rpc_url(addr, &format!("/api/item/thumbnail?id={eagle_id}"));
        let resp = client.get(&url).send().await.expect("get vector thumb");
        assert_eq!(resp.status(), StatusCode::OK, "{eagle_id}");
        assert_eq!(
            header_text(&resp, "content-type"),
            "image/webp",
            "{eagle_id}"
        );
        assert_inert(&resp, false);
        let etag = header_text(&resp, "etag");
        assert!(
            etag.contains("-svg-webp-v2-512-1536"),
            "unexpected etag {etag}"
        );
        let body = resp.bytes().await.expect("webp bytes");
        assert!(
            body.len() >= 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WEBP",
            "{eagle_id}"
        );
        let decoded = image::load_from_memory(&body).expect("decode webp");
        assert!(
            decoded.width() >= 512,
            "upscaled tiny icon width={}",
            decoded.width()
        );

        let cached = client
            .get(&url)
            .header(header::IF_NONE_MATCH, &etag)
            .send()
            .await
            .expect("conditional vector thumb");
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED, "{eagle_id}");

        // Hold all SVG render permits so a second unconditional GET can only succeed via cache hit.
        let _permits = state
            .svg_render
            .try_acquire_many(crate::state::SVG_RENDER_PERMITS as u32)
            .expect("drain svg_render permits");
        let hit = client.get(&url).send().await.expect("cached vector thumb");
        assert_eq!(hit.status(), StatusCode::OK, "{eagle_id}");
        assert_eq!(header_text(&hit, "etag"), etag, "{eagle_id}");
        assert_eq!(
            hit.bytes().await.expect("cached webp bytes"),
            body,
            "{eagle_id}"
        );
    }
    assert_eq!(
        state
            .svg_thumb_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len(),
        2
    );

    // Clear the in-memory cache (simulating a daemon restart) and drain all SVG render permits:
    // the disk render cache under `<data_dir>/render_cache/` still serves the cached WebP!
    state
        .svg_thumb_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    let _permits = state
        .svg_render
        .try_acquire_many(crate::state::SVG_RENDER_PERMITS as u32)
        .expect("drain svg_render permits for disk cache check");
    let disk_hit = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=VECSVG0001"))
        .send()
        .await
        .expect("disk-cached vector thumb");
    assert_eq!(disk_hit.status(), StatusCode::OK);
    assert_eq!(header_text(&disk_hit, "content-type"), "image/webp");
    assert_eq!(
        state
            .svg_thumb_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len(),
        1,
        "disk hit repopulates memory LRU"
    );
}

#[tokio::test]
async fn item_pdf_info_revalidates_with_etag_no_cache_and_updates_on_file_change() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());

    let pdf_two_pages = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
        2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
        3 0 obj << /Type /Page /Parent 2 0 R >> endobj\n\
        4 0 obj << /Type /Page /Parent 2 0 R >> endobj\n%%EOF\n";
    let pdf_three_pages = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
        2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >> endobj\n\
        3 0 obj << /Type /Page /Parent 2 0 R >> endobj\n\
        4 0 obj << /Type /Page /Parent 2 0 R >> endobj\n\
        5 0 obj << /Type /Page /Parent 2 0 R >> endobj\n%%EOF\n";

    let pdf_dir = data.path().join("uploads").join("EAGLEPDFETAG.info");
    fs::create_dir_all(&pdf_dir).expect("pdf dir");
    let pdf_path = pdf_dir.join("deck.pdf");
    fs::write(&pdf_path, pdf_two_pages).expect("write 2-page pdf");
    seed_item(&state, 1, "EAGLEPDFETAG", "deck", "pdf", &[], &[]);

    let addr = spawn_daemon_with(state).await;
    let client = reqwest::Client::new();
    let url = rpc_url(addr, "/api/item/pdf-info?id=EAGLEPDFETAG");

    let first = client.get(&url).send().await.expect("first pdf-info");
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(header_text(&first, "cache-control"), "private, no-cache");
    assert_inert(&first, false);
    let etag = header_text(&first, "etag");
    assert!(etag.ends_with("-pdf-info\""), "unexpected etag {etag}");
    let body: Value = first.json().await.expect("first json");
    assert_eq!(body["data"]["pageCount"], 2);

    let not_mod = client
        .get(&url)
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .expect("304 pdf-info");
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(header_text(&not_mod, "etag"), etag);
    assert_eq!(header_text(&not_mod, "cache-control"), "private, no-cache");
    assert_inert(&not_mod, false);
    assert!(not_mod.bytes().await.expect("empty 304").is_empty());

    // Rewriting the PDF changes its size/mtime -> ETag changes and 200 returns the updated count.
    fs::write(&pdf_path, pdf_three_pages).expect("write 3-page pdf");
    let updated = client
        .get(&url)
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .expect("updated pdf-info");
    assert_eq!(updated.status(), StatusCode::OK);
    assert_eq!(header_text(&updated, "cache-control"), "private, no-cache");
    assert_inert(&updated, false);
    let new_etag = header_text(&updated, "etag");
    assert_ne!(new_etag, etag);
    let updated_body: Value = updated.json().await.expect("updated json");
    assert_eq!(updated_body["data"]["pageCount"], 3);
}

#[cfg(unix)]
#[tokio::test]
async fn svg_thumbnail_continues_to_remaining_info_dirs_after_containment_error() {
    use std::os::unix::fs::symlink;

    let data = tempfile::tempdir().expect("data dir");
    let library = tempfile::tempdir().expect("library dir");
    let outside = tempfile::tempdir().expect("outside dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    set_library_root(&state, library.path());

    let xmlns = concat!("http", ":", "//", "www.w3.org/2000/svg");
    let svg_xml = format!(
        "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"32\" viewBox=\"0 0 32 32\">\
           <rect width=\"32\" height=\"32\" fill=\"rgb(30,144,255)\"/>\
         </svg>"
    );
    let outside_svg = outside.path().join("escaped.svg");
    fs::write(&outside_svg, &svg_xml).expect("write outside svg");

    // Uploads dir contains an escaping symlink; library dir has a valid contained SVG.
    let uploads_info = data.path().join("uploads").join("VECFALLBACK1.info");
    fs::create_dir_all(&uploads_info).expect("uploads info");
    symlink(&outside_svg, uploads_info.join("icon.svg")).expect("symlink");

    let library_info = library.path().join("images").join("VECFALLBACK1.info");
    fs::create_dir_all(&library_info).expect("library info");
    fs::write(library_info.join("icon.svg"), &svg_xml).expect("library svg");

    seed_item(&state, 1, "VECFALLBACK1", "icon", "svg", &[], &[]);
    let addr = spawn_daemon_with(state).await;

    let resp = reqwest::get(rpc_url(addr, "/api/item/thumbnail?id=VECFALLBACK1"))
        .await
        .expect("fallback svg thumb");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_text(&resp, "content-type"), "image/webp");
}

#[tokio::test]
async fn concurrent_svg_thumbnail_requests_coalesce_via_single_flight() {
    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());

    let xmlns = concat!("http", ":", "//", "www.w3.org/2000/svg");
    let svg_xml = format!(
        "<svg xmlns=\"{xmlns}\" width=\"64\" height=\"64\" viewBox=\"0 0 64 64\">\
           <circle cx=\"32\" cy=\"32\" r=\"24\" fill=\"rgb(220,38,38)\" fill-opacity=\"0.5\"/>\
         </svg>"
    );
    let svg_dir = data.path().join("uploads").join("SFSVG00001.info");
    fs::create_dir_all(&svg_dir).expect("svg dir");
    fs::write(svg_dir.join("badge.svg"), &svg_xml).expect("write svg");
    seed_item(&state, 1, "SFSVG00001", "badge", "svg", &[], &[]);

    // Leave only 1 render permit free so N concurrent requests must coalesce cleanly.
    let _held = state
        .svg_render
        .try_acquire_many((crate::state::SVG_RENDER_PERMITS - 1) as u32)
        .expect("hold n-1 svg permits");

    let addr = spawn_daemon_with(state.clone()).await;
    let client = reqwest::Client::new();
    let url = rpc_url(addr, "/api/item/thumbnail?id=SFSVG00001");

    let mut handles = Vec::new();
    for _ in 0..8 {
        let client = client.clone();
        let url = url.clone();
        handles.push(tokio::spawn(async move {
            let resp = client.get(&url).send().await.expect("send coalesced svg");
            let status = resp.status();
            let ct = header_text(&resp, "content-type");
            let bytes = resp.bytes().await.expect("body");
            (status, ct, bytes)
        }));
    }

    let mut first_body = None;
    for handle in handles {
        let (status, ct, bytes) = handle.await.expect("join");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ct, "image/webp");
        let decoded = image::load_from_memory(&bytes)
            .expect("decode alpha webp")
            .to_rgba8();
        let center = decoded
            .get_pixel(decoded.width() / 2, decoded.height() / 2)
            .0;
        assert!(
            (120..=136).contains(&center[3]),
            "alpha transparency preserved in WebP: {center:?}"
        );
        if let Some(ref expected) = first_body {
            assert_eq!(&bytes, expected);
        } else {
            first_body = Some(bytes);
        }
    }
    assert_eq!(state.svg_thumb_flight.in_flight_count(), 0);
}

#[tokio::test]
async fn item_infos_batches_dedups_enforces_cap_auth_and_locked_folder_isolation() {
    use argon2::password_hash::{PasswordHasher as _, SaltString};

    let data = tempfile::tempdir().expect("data dir");
    let control =
        std::sync::Arc::new(ServerControl::new(data.path(), 47121, true).expect("control"));
    let token_a = control.mobile_token();

    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, None, "Public", None);
    seed_folder(&state, 2, None, "Vault", None);
    seed_item(
        &state,
        1,
        "PUBITEM0001",
        "alpha",
        "png",
        &["study"],
        &[FolderId(1)],
    );
    seed_item(&state, 2, "PUBITEM0002", "beta", "jpg", &[], &[FolderId(1)]);
    seed_item(
        &state,
        3,
        "VAULTITEM03",
        "secret",
        "png",
        &[],
        &[FolderId(2)],
    );
    let private_hash = blake3::hash(b"private photo").to_hex().to_string();
    sql(
        &state,
        &format!("UPDATE items SET blake3_hash=X'{private_hash}' WHERE id=3;"),
    );
    let salt = SaltString::from_b64("c2FsdHlzYWx0eXNhbHQ").expect("salt");
    let params = argon2::Params::new(1024, 1, 1, None).expect("argon2 params");
    let phc = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password(b"vault-pass", &salt)
        .expect("hash password")
        .to_string();
    sql(
        &state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"{phc}\"}}' WHERE id = 2;"
        ),
    );

    let router = build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some("rpc-token".to_string()),
            extra_bearer_tokens: Vec::new(),
            allow_non_loopback_host: true,
            disable_browser_extensions: false,
            server: Some(control.clone()),
            listen_addr: Some(SocketAddr::from(([0, 0, 0, 0], 47121))),
        },
    );
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();

    // 1. Unauthenticated caller is rejected with 401.
    let unauth = client
        .post(rpc_url(addr, "/api/item/infos"))
        .json(&json!({ "ids": ["PUBITEM0001"] }))
        .send()
        .await
        .expect("unauth item infos");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Pair Device A and Device B so we can verify per-session unlock isolation.
    let resp = client
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(&token_a)
        .header("X-Suzaku-Device-Name", "Device A")
        .send()
        .await
        .expect("pair A");
    assert_eq!(resp.status(), StatusCode::OK);
    let (st, _) = get_authed_json(addr, "/api/server/pairing", "rpc-token").await;
    assert_eq!(st, StatusCode::OK);
    let token_b = control.mobile_token();
    let resp = client
        .get(rpc_url(addr, "/api/library/info"))
        .bearer_auth(&token_b)
        .header("X-Suzaku-Device-Name", "Device B")
        .send()
        .await
        .expect("pair B");
    assert_eq!(resp.status(), StatusCode::OK);

    // 3. Batch lookup deduplicates raw IDs and Eagle/numeric aliases, omits missing & locked items.
    let resp = client
        .post(rpc_url(addr, "/api/item/infos"))
        .bearer_auth(&token_a)
        .json(&json!({
            "ids": ["PUBITEM0002", "VAULTITEM03", "MISSING999", "PUBITEM0001", "PUBITEM0002", 1]
        }))
        .send()
        .await
        .expect("batch lookup locked");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.expect("parse batch body");
    assert_eq!(ids_of(&body["data"]), ["PUBITEM0002", "PUBITEM0001"]);

    // 4. Empty ids array returns empty array.
    let resp = client
        .post(rpc_url(addr, "/api/item/infos"))
        .bearer_auth(&token_a)
        .json(&json!({ "ids": [] }))
        .send()
        .await
        .expect("empty batch lookup");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.expect("parse empty body");
    assert_eq!(body["data"], json!([]));

    // 5. Cap enforcement: > MAX_BATCH_INFO_ITEMS (64) returns 400 Bad Request.
    let too_many: Vec<String> = (0..=crate::api::MAX_BATCH_INFO_ITEMS)
        .map(|i| format!("ID{i}"))
        .collect();
    let resp = client
        .post(rpc_url(addr, "/api/item/infos"))
        .bearer_auth(&token_a)
        .json(&json!({ "ids": too_many }))
        .send()
        .await
        .expect("over cap");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 6. Invalid payloads return 400 Bad Request.
    let resp = client
        .post(rpc_url(addr, "/api/item/infos"))
        .bearer_auth(&token_a)
        .json(&json!({ "ids": "not-an-array" }))
        .send()
        .await
        .expect("non-array ids");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = client
        .post(rpc_url(addr, "/api/item/infos"))
        .bearer_auth(&token_a)
        .json(&json!({ "ids": [true] }))
        .send()
        .await
        .expect("invalid id element");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 7. Unlock folder 2 ONLY for Device A: Device A sees VAULTITEM03, Device B still does NOT.
    let unlock = client
        .post(rpc_url(addr, "/api/folder/unlock"))
        .bearer_auth(&token_a)
        .json(&json!({ "folderId": "2", "password": "vault-pass" }))
        .send()
        .await
        .expect("unlock vault for A");
    assert_eq!(unlock.status(), StatusCode::OK);

    let resp_a = client
        .post(rpc_url(addr, "/api/item/infos"))
        .bearer_auth(&token_a)
        .json(&json!({ "ids": ["PUBITEM0001", "VAULTITEM03"] }))
        .send()
        .await
        .expect("device A after unlock");
    assert_eq!(resp_a.status(), StatusCode::OK);
    let body_a: Value = resp_a.json().await.expect("parse A");
    assert_eq!(ids_of(&body_a["data"]), ["PUBITEM0001", "VAULTITEM03"]);

    let resp_b = client
        .post(rpc_url(addr, "/api/item/infos"))
        .bearer_auth(&token_b)
        .json(&json!({ "ids": ["PUBITEM0001", "VAULTITEM03"] }))
        .send()
        .await
        .expect("device B stays isolated");
    assert_eq!(resp_b.status(), StatusCode::OK);
    let body_b: Value = resp_b.json().await.expect("parse B");
    assert_eq!(ids_of(&body_b["data"]), ["PUBITEM0001"]);

    // A hash probe must respect the same per-device locks as item lookup.
    for (token, expected) in [(&token_a, json!([private_hash])), (&token_b, json!([]))] {
        let reply: Value = client
            .post(rpc_url(addr, "/api/item/check-hashes"))
            .bearer_auth(token)
            .json(&json!({"hashes":[private_hash]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reply["data"]["existing"], expected);
    }
}

#[tokio::test]
async fn hierarchical_tags_expand_in_dsl_and_tags_param_and_exact_mode_limits_to_direct() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let state = DaemonState::open(&dir.path().join("library.db")).expect("open state");
    seed_item(
        &state,
        1,
        "HTAG000000001",
        "direct_light",
        "png",
        &["lighting"],
        &[],
    );
    seed_item(&state, 2, "HTAG000000002", "rim_shot", "png", &["rim"], &[]);
    seed_item(
        &state,
        3,
        "HTAG000000003",
        "plain_shot",
        "png",
        &["other"],
        &[],
    );
    {
        let db = state.lock_db().expect("lock db");
        let lighting = db
            .list_tags()
            .unwrap()
            .into_iter()
            .find(|t| t.name == "lighting")
            .unwrap();
        let studio =
            phoenix_db::manage::create_tag(db.conn(), "studio", None, Some(lighting.id)).unwrap();
        let rim = db
            .list_tags()
            .unwrap()
            .into_iter()
            .find(|t| t.name == "rim")
            .unwrap();
        phoenix_db::manage::reparent_tag(db.conn(), rim.id, Some(studio.id)).unwrap();
    }
    let addr = spawn_daemon_with(state.clone()).await;

    let query_ids = |query: String| async move {
        let (status, body) = get_json(addr, &format!("/api/item/list?{query}")).await;
        assert_eq!(status, StatusCode::OK, "{query}");
        let mut ids: Vec<String> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };

    assert_eq!(
        query_ids("dsl=tag%3Alighting".into()).await,
        vec!["HTAG000000001", "HTAG000000002"]
    );
    assert_eq!(
        query_ids("dsl=%23studio".into()).await,
        vec!["HTAG000000002"]
    );
    assert_eq!(
        query_ids("dsl=exact_tag%3Alighting".into()).await,
        vec!["HTAG000000001"]
    );
    assert_eq!(
        query_ids("dsl=-tag%3Alighting".into()).await,
        vec!["HTAG000000003"]
    );
    assert_eq!(
        query_ids("dsl=-exact_tag%3Alighting".into()).await,
        vec!["HTAG000000002", "HTAG000000003"]
    );
    assert_eq!(
        query_ids("tags=lighting".into()).await,
        vec!["HTAG000000001", "HTAG000000002"]
    );
    assert_eq!(
        query_ids("tags=lighting&exactTags=true".into()).await,
        vec!["HTAG000000001"]
    );
}

#[path = "library_api_tests.rs"]
mod library_api;
#[path = "rules_api_tests.rs"]
mod rules_api_tests;
