//! Tests for the library-management routes and their MCP tools (trash, permanent delete,
//! media refresh, folders, tags and tag groups, library history). A child of `api_tests`, so it
//! shares its HTTP helpers.

use super::*;
use crate::mcp::dispatch_mcp_tool_with_state;
use phoenix_protocol::McpToolCall;
use rusqlite::OptionalExtension;

fn trashed_at(state: &DaemonState, id: u32) -> Option<i64> {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row(
            "SELECT trashed_at_ms FROM items WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .expect("item row")
}

fn item_exists(state: &DaemonState, id: u32) -> bool {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
            [id],
            |row| row.get(0),
        )
        .expect("exists")
}

/// Three items; item 3 is already in the trash (trashed at 7).
fn trash_state() -> DaemonState {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_item(&state, 1, "TRASH0000001", "one", "jpg", &[], &[]);
    seed_item(&state, 2, "TRASH0000002", "two", "jpg", &[], &[]);
    seed_item(&state, 3, "TRASH0000003", "three", "jpg", &[], &[]);
    sql(&state, "UPDATE items SET trashed_at_ms = 7 WHERE id = 3");
    state
}

/// A `desktop_settings.json` with the given body, as the desktop writes it.
fn settings_file(dir: &FsPath, body: &str) -> std::path::PathBuf {
    let path = dir.join("desktop_settings.json");
    fs::write(&path, body).expect("settings");
    path
}

fn mcp(state: &DaemonState, name: &str, arguments: Value) -> phoenix_protocol::McpToolResult {
    crate::mcp::dispatch_mcp_tool_with_state(
        state,
        &McpToolCall {
            name: name.to_string(),
            arguments,
        },
    )
}

#[tokio::test]
async fn move_to_trash_takes_eagles_body_and_undoes_only_what_it_moved() {
    let state = trash_state();
    let addr = spawn_daemon_with(state.clone()).await;

    // Eagle's body, mixed with an item that is already in the trash and a numeric id.
    let (status, body) = post_json(
        addr,
        "/api/item/moveToTrash",
        json!({ "itemIds": ["TRASH0000001", "2", "TRASH0000003"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "success");
    assert_eq!(
        body["data"]["trashed"],
        json!(["TRASH0000001", "TRASH0000002"])
    );
    assert_eq!(body["data"]["alreadyTrashed"], json!(["TRASH0000003"]));
    assert!(trashed_at(&state, 1).is_some() && trashed_at(&state, 2).is_some());
    let change_set_id = body["data"]["changeSetId"].clone();
    assert!(change_set_id.is_u64(), "{body}");

    // A repeat changes nothing and opens no change set.
    let (status, again) = post_json(
        addr,
        "/api/item/moveToTrash",
        json!({ "itemIds": ["TRASH0000001"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["data"]["changeSetId"], Value::Null);
    assert_eq!(again["data"]["trashed"], json!([]));

    // Undo puts back the two it moved; the item that was trashed before stays trashed.
    let (status, undone) = post_json(
        addr,
        "/api/changeset/undo",
        json!({ "changeSetId": change_set_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone}");
    assert_eq!(undone["data"]["undoneOps"], 2);
    assert_eq!(trashed_at(&state, 1), None);
    assert_eq!(trashed_at(&state, 2), None);
    assert_eq!(trashed_at(&state, 3), Some(7));
}

#[tokio::test]
async fn restore_from_trash_is_undoable_and_keeps_the_original_trash_time() {
    let state = trash_state();
    let addr = spawn_daemon_with(state.clone()).await;
    let (status, body) = post_json(
        addr,
        "/api/item/restoreFromTrash",
        json!({ "itemIds": ["TRASH0000003", "TRASH0000001"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["restored"], json!(["TRASH0000003"]));
    assert_eq!(body["data"]["notInTrash"], json!(["TRASH0000001"]));
    assert_eq!(trashed_at(&state, 3), None);

    let (status, undone) = post_json(
        addr,
        "/api/changeset/undo",
        json!({ "changeSetId": body["data"]["changeSetId"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone}");
    assert_eq!(
        trashed_at(&state, 3),
        Some(7),
        "undo restores the trash time"
    );
}

#[tokio::test]
async fn trash_routes_refuse_unknown_ids_and_bad_bodies_without_writing() {
    let state = trash_state();
    let addr = spawn_daemon_with(state.clone()).await;
    for path in ["/api/item/moveToTrash", "/api/item/restoreFromTrash"] {
        let (status, body) = post_json(
            addr,
            path,
            json!({ "itemIds": ["TRASH0000001", "NOPE", "TRASH0000003"] }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert!(body["error"].as_str().unwrap().contains("NOPE"), "{body}");
        for bad in [
            json!({}),
            json!({ "itemIds": [] }),
            json!({ "itemIds": "1" }),
        ] {
            let (status, _) = post_json(addr, path, bad.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {bad}");
        }
    }
    assert_eq!(trashed_at(&state, 1), None);
    assert_eq!(trashed_at(&state, 3), Some(7));
}

#[tokio::test]
async fn library_writes_are_refused_while_read_only_mode_is_on() {
    let dir = tempfile::tempdir().expect("dir");
    let state = trash_state().with_mcp_settings(settings_file(
        dir.path(),
        r#"{ "read_only_mode": true, "mcp_write_mode": "DirectControl" }"#,
    ));
    let addr = spawn_router(build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(LOCAL.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;
    for (path, body) in [
        (
            "/api/item/moveToTrash",
            json!({ "itemIds": ["TRASH0000001"] }),
        ),
        (
            "/api/item/restoreFromTrash",
            json!({ "itemIds": ["TRASH0000003"] }),
        ),
        (
            "/api/item/deletePermanently",
            json!({ "itemIds": ["TRASH0000003"] }),
        ),
        ("/api/item/emptyTrash", json!({})),
        ("/api/item/refreshPalette", json!({ "id": "TRASH0000001" })),
        (
            "/api/item/refreshThumbnail",
            json!({ "id": "TRASH0000001" }),
        ),
    ] {
        let (status, reply) = post_as(addr, path, LOCAL, body).await;
        assert_eq!(status, StatusCode::LOCKED, "{path}: {reply}");
    }
    // MCP: Direct Control is granted, Read-Only Mode still refuses.
    let refused = mcp(
        &state,
        "suzaku_move_to_trash",
        json!({ "item_ids": ["TRASH0000001"] }),
    );
    assert!(!refused.ok);
    assert_eq!(
        refused.payload["error"], "read_only",
        "{:?}",
        refused.payload
    );
    assert_eq!(trashed_at(&state, 1), None);
    assert!(item_exists(&state, 3));

    // Turning it off unlocks at once (the file is read on every call).
    settings_file(dir.path(), r#"{ "read_only_mode": false }"#);
    let (status, reply) = post_as(
        addr,
        "/api/item/moveToTrash",
        LOCAL,
        json!({ "itemIds": ["TRASH0000001"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

/// `POST` routes that never change the library, so they work in Read-Only Mode too.
const POST_ROUTES_THAT_ONLY_READ: &[&str] = &[
    "/api/item/infos",
    "/api/item/check-hashes",
    "/api/item/checkUrls",
    "/api/item/similar",
    "/api/rules/preview",
    "/api/assistant/chat",
    // Which folders one session has unlocked, kept in memory.
    "/api/folder/unlock",
    "/api/folder/lock",
    // The desktop's own command channel; the desktop checks Read-Only Mode itself.
    "/api/desktop/result",
    "/api/desktop/command",
    "/api/desktop/disconnect",
    // RPC and MCP carry reads too: their writing calls are checked one by one.
    "/rpc",
    "/rpc/bin",
    "/mcp",
];

/// Every other `POST` route answers `423` in Read-Only Mode, for a local tool as for a paired
/// phone (one check serves both). The routes come from the router's source, so a new one has to be blocked or listed above.
#[tokio::test]
async fn every_route_that_writes_is_refused_while_read_only_mode_is_on() {
    let source = include_str!("http.rs");
    let source = &source[..source
        .find("#[cfg(test)]")
        .expect("tests follow the router")];
    let routes: Vec<&str> = source
        .split(".route(")
        .skip(1)
        .filter_map(|part| {
            let part = part.trim_start();
            let path = match part.strip_prefix('"') {
                Some(literal) => literal.split('"').next()?,
                // The desktop's own device list, not the library.
                None if ["PAIRING_PATH", "DEVICES_PATH", "REVOKE_DEVICE_PATH"]
                    .iter()
                    .any(|name| part.starts_with(name)) =>
                {
                    return None;
                }
                None => panic!("give this route a literal path: {}", &part[..40]),
            };
            part.contains("post(").then_some(path)
        })
        .filter(|path| !POST_ROUTES_THAT_ONLY_READ.contains(path))
        .collect();
    assert!(routes.len() > 45, "routes were not found: {routes:?}");
    for other in [
        " put(", ".put(", " patch(", ".patch(", " delete(", ".delete(", ".nest(", ".merge(",
    ] {
        assert!(!source.contains(other), "this test does not cover {other}");
    }

    let dir = tempfile::tempdir().expect("dir");
    let state = trash_state().with_mcp_settings(settings_file(
        dir.path(),
        r#"{ "read_only_mode": true, "mcp_write_mode": "DirectControl" }"#,
    ));
    let addr = spawn_router(build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(LOCAL.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;
    // Enough of a body for any of them to reach its check.
    let body = json!({
        "id": "TRASH0000001", "itemId": "TRASH0000001", "ids": ["TRASH0000001"],
        "itemIds": ["TRASH0000001"], "update": { "star": 3 }, "star": 3, "mode": "newItem",
        "imageEdit": { "turns": 1 }, "scope": "all", "action": "favorite", "expected": 1,
        "name": "x", "names": ["x"], "newName": "y", "tag": "x", "group": "g",
        "tags": [{ "name": "x", "group": "g" }], "addTags": ["x"], "annotation": "note",
        "commentId": "c1", "proposalId": "p", "changeSetId": "7", "filename": "a.png",
        "dataBase64": "AAAA", "url": "https://example.com/a.png", "items": [], "folderId": "1",
        "pluginId": "p", "sourceId": "s", "autoInstallOnAdd": true, "enabled": true,
        "positionMs": 0, "script": "{}", "offsetMs": 0,
    });
    // Routes that read their own body before the check.
    let trash_ids = json!({ "itemIds": ["TRASH0000001"] });
    let own_body = |path: &str| match path {
        "/api/folder/move" => json!({ "folderId": "1", "parent": null }),
        "/api/folder/delete" => json!({ "folderId": "1", "mode": "cascade" }),
        "/api/item/moveToTrash" | "/api/item/restoreFromTrash" | "/api/item/deletePermanently" => {
            trash_ids.clone()
        }
        "/api/item/tags" => json!({ "ids": ["TRASH0000001"], "addTags": ["x"], "source": "s" }),
        "/api/tag/rename" => json!({ "name": "x", "newName": "y", "oldName": "x" }),
        "/api/tag/merge" => json!({ "source": "x", "target": "y" }),
        "/api/smartFolder/create" => json!({ "name": "x", "conditions": [] }),
        "/api/smartFolder/update" => {
            json!({ "id": "1", "name": "x", "conditions": [] })
        }
        "/api/item/addFromURLs" => json!({ "items": [{ "url": "https://example.com/a.png" }] }),
        "/api/item/addFromPaths" => json!({ "items": [{ "path": "/a.png" }] }),
        _ => body.clone(),
    };
    let mut open = Vec::new();
    for path in routes {
        let (status, reply) = post_as(addr, path, LOCAL, own_body(path)).await;
        if status != StatusCode::LOCKED {
            open.push(format!("{path}: {status} {reply}"));
        }
    }
    assert!(open.is_empty(), "not blocked:\n{}", open.join("\n"));
}

#[tokio::test]
async fn read_only_mode_is_reported_and_still_allows_a_batch_preview() {
    let dir = tempfile::tempdir().expect("dir");
    let state =
        trash_state().with_mcp_settings(settings_file(dir.path(), r#"{ "read_only_mode": true }"#));
    let addr = spawn_daemon_with(state).await;
    let (status, reply) = post_json(
        addr,
        "/api/item/update-matching",
        json!({ "scope": "all", "action": "favorite", "preview": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (_, info) = get_json(addr, "/api/library/info?mobile=1").await;
    assert_eq!(info["data"]["readOnlyMode"], true, "{info}");
    settings_file(dir.path(), r#"{ "read_only_mode": false }"#);
    let (_, info) = get_json(addr, "/api/library/info?mobile=1").await;
    assert_eq!(info["data"]["readOnlyMode"], false, "{info}");
}

#[test]
fn rpc_and_mcp_change_sets_are_refused_while_read_only_mode_is_on() {
    let dir = tempfile::tempdir().expect("dir");
    let state = trash_state().with_mcp_settings(settings_file(
        dir.path(),
        r#"{ "read_only_mode": true, "mcp_write_mode": "DirectControl" }"#,
    ));
    let undo = phoenix_protocol::RpcRequest::UndoChangeSet {
        id: phoenix_core::ChangeSetId(7),
    };
    match state.handle_rpc(undo) {
        phoenix_protocol::RpcResponse::Error { code, message } => {
            assert_eq!(code, "read_only", "{message}");
            assert!(message.contains("Read-Only Mode is on"), "{message}");
        }
        other => panic!("expected read_only RPC error, got {other:?}"),
    }
    for (tool, arguments) in [
        ("suzaku_undo_change_set", json!({ "change_set_id": 7 })),
        (
            "suzaku_apply_change_set",
            json!({ "summary": "s", "ops": [] }),
        ),
        (
            "suzaku_add_comment",
            json!({ "item_id": 1, "annotation": "note" }),
        ),
        ("suzaku_create_tag", json!({ "name": "ro_tag" })),
        (
            "suzaku_set_tag_parent",
            json!({ "tag": "ro_tag", "parent": null }),
        ),
    ] {
        let refused = mcp(&state, tool, arguments);
        assert!(!refused.ok);
        assert_eq!(
            refused.payload["error"], "read_only",
            "{:?}",
            refused.payload
        );
    }
}

#[tokio::test]
async fn trash_routes_need_a_token_and_permanent_delete_needs_the_local_one() {
    let state = trash_state();
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let paths = [
        "/api/item/moveToTrash",
        "/api/item/restoreFromTrash",
        "/api/item/deletePermanently",
        "/api/item/emptyTrash",
        "/api/item/refreshPalette",
        "/api/item/refreshThumbnail",
    ];
    for path in paths {
        let response = reqwest::Client::new()
            .post(rpc_url(addr, path))
            .json(&json!({ "itemIds": ["TRASH0000003"], "id": "TRASH0000003" }))
            .send()
            .await
            .expect("post");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    // A paired phone may trash and restore (as with `item/update`'s `trash`), and undo it.
    let (status, body) = post_as(
        addr,
        "/api/item/moveToTrash",
        PHONE,
        json!({ "itemIds": ["TRASH0000001"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, undone) = post_as(
        addr,
        "/api/changeset/undo",
        PHONE,
        json!({ "changeSetId": body["data"]["changeSetId"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone}");
    // ...but never delete anything for good.
    for (path, body) in [
        (
            "/api/item/deletePermanently",
            json!({ "itemIds": ["TRASH0000003"] }),
        ),
        ("/api/item/emptyTrash", json!({})),
    ] {
        let (status, reply) = post_as(addr, path, PHONE, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {reply}");
    }
    assert!(item_exists(&state, 3));
}

#[tokio::test]
async fn delete_permanently_only_takes_trashed_items_and_removes_their_upload_copies() {
    let data = tempfile::tempdir().expect("data dir");
    let state = trash_state().with_data_dir(data.path());
    sql(&state, "UPDATE items SET trashed_at_ms = 9 WHERE id = 2");
    for id in ["TRASH0000002", "TRASH0000003"] {
        let info = data.path().join("uploads").join(format!("{id}.info"));
        fs::create_dir_all(&info).expect("info dir");
        fs::write(info.join("x.jpg"), b"x").expect("file");
    }
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // An item that is not in the trash fails the whole call: nothing is deleted.
    let (status, body) = post_as(
        addr,
        "/api/item/deletePermanently",
        LOCAL,
        json!({ "itemIds": ["TRASH0000002", "TRASH0000001"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("TRASH0000001"));
    assert!(item_exists(&state, 2));
    let (status, body) = post_as(
        addr,
        "/api/item/deletePermanently",
        LOCAL,
        json!({ "itemIds": ["NOPE"] }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = post_as(
        addr,
        "/api/item/deletePermanently",
        LOCAL,
        json!({ "itemIds": ["TRASH0000002"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["deleted"], 1);
    assert_eq!(body["data"]["deletedIds"], json!(["TRASH0000002"]));
    assert_eq!(body["data"]["uploadDirsRemoved"], 1);
    assert_eq!(body["data"]["undoable"], false);
    assert!(!item_exists(&state, 2));
    assert!(item_exists(&state, 3), "only the named item is deleted");
    assert!(!data.path().join("uploads/TRASH0000002.info").exists());
    assert!(data.path().join("uploads/TRASH0000003.info").exists());

    // Phones learn about it through the delta sync's tombstones.
    let (status, delta) = get_json(addr, "/api/sync/delta?since=0").await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "LAN mode needs the token: {delta}"
    );
    let response = reqwest::Client::new()
        .get(rpc_url(addr, "/api/sync/delta?since=0"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("delta");
    let delta: Value = response.json().await.expect("json");
    assert_eq!(
        delta["data"]["deletedIds"],
        json!(["TRASH0000002"]),
        "{delta}"
    );

    // Empty Trash takes the rest.
    let (status, body) = post_as(addr, "/api/item/emptyTrash", LOCAL, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["deleted"], 1);
    assert!(!item_exists(&state, 3));
    assert!(item_exists(&state, 1), "a live item is never purged");
}

#[tokio::test]
async fn refresh_rewrites_only_suzakus_own_thumbnail_and_stores_the_palette() {
    let data = tempfile::tempdir().expect("data dir");
    let library = tempfile::tempdir().expect("library dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    set_library_root(&state, library.path());
    // An uploaded item (Suzaku's files) and an Eagle library item.
    seed_item(&state, 1, "OWNED0000001", "own", "png", &[], &[]);
    seed_item(&state, 2, "EAGLE0000002", "eagle", "png", &[], &[]);
    let owned = data.path().join("uploads/OWNED0000001.info");
    let eagle = library.path().join("images/EAGLE0000002.info");
    for dir in [&owned, &eagle] {
        fs::create_dir_all(dir).expect("info dir");
    }
    fs::write(owned.join("own.png"), png_bytes(64, 32)).expect("original");
    fs::write(owned.join("own_thumbnail.jpg"), b"stale").expect("old thumb");
    fs::write(eagle.join("eagle.png"), png_bytes(30, 60)).expect("original");
    fs::write(eagle.join("eagle_thumbnail.png"), b"eagle's").expect("eagle thumb");
    let addr = spawn_daemon_with(state.clone()).await;

    let (status, body) = post_json(
        addr,
        "/api/item/refreshThumbnail",
        json!({ "id": "OWNED0000001" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "success");
    assert_eq!(body["data"]["thumbnailRewritten"], true);
    assert_eq!(
        (
            body["data"]["width"].clone(),
            body["data"]["height"].clone()
        ),
        (json!(64), json!(32))
    );
    assert!(!body["data"]["palettes"].as_array().unwrap().is_empty());
    let thumbs: Vec<String> = listing(&owned)
        .into_iter()
        .filter(|name| name.contains("_thumbnail"))
        .collect();
    assert_eq!(thumbs.len(), 1, "{thumbs:?}");
    assert_ne!(fs::read(owned.join(&thumbs[0])).unwrap(), b"stale");

    // The Eagle library item gets its palette and size, but its files are left alone.
    let library_before = listing(library.path());
    for path in ["/api/item/refreshThumbnail", "/api/item/refreshPalette"] {
        let (status, body) = post_json(addr, path, json!({ "id": "EAGLE0000002" })).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["data"]["thumbnailRewritten"], false);
        assert_eq!(body["data"]["height"], 60);
    }
    assert_eq!(listing(library.path()), library_before);
    assert_eq!(
        fs::read(eagle.join("eagle_thumbnail.png")).unwrap(),
        b"eagle's"
    );
    let palettes: i64 = state
        .db
        .lock()
        .unwrap()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM item_palettes WHERE item_id = 2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(palettes > 0);

    let (status, _) = post_json(addr, "/api/item/refreshPalette", json!({ "id": "NOPE" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = post_json(addr, "/api/item/refreshPalette", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[test]
fn mcp_trash_tools_need_direct_control_and_undo_through_the_change_set() {
    let dir = tempfile::tempdir().expect("dir");
    let state = trash_state().with_mcp_settings(settings_file(
        dir.path(),
        r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl" }"#,
    ));
    let names: Vec<String> = crate::mcp::list_mcp_tools()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();
    for tool in [
        "suzaku_move_to_trash",
        "suzaku_restore_from_trash",
        "suzaku_delete_permanently",
        "suzaku_empty_trash",
        "suzaku_refresh_item",
    ] {
        assert!(names.iter().any(|name| name == tool), "{tool} listed");
    }

    let moved = mcp(
        &state,
        "suzaku_move_to_trash",
        json!({ "item_ids": [1, "TRASH0000002"] }),
    );
    assert!(moved.ok, "{:?}", moved.payload);
    assert_eq!(
        moved.payload["trashed"],
        json!(["TRASH0000001", "TRASH0000002"])
    );
    let change_set_id = moved.payload["change_set_id"]
        .as_u64()
        .expect("undo handle");
    let undone = mcp(
        &state,
        "suzaku_undo_change_set",
        json!({ "change_set_id": change_set_id }),
    );
    assert!(undone.ok, "{:?}", undone.payload);
    assert_eq!(trashed_at(&state, 1), None);

    // Permanent delete is explicit: only trashed items, and Empty Trash needs `confirm`.
    let live = mcp(
        &state,
        "suzaku_delete_permanently",
        json!({ "item_ids": [1] }),
    );
    assert_eq!(live.payload["error"], "conflict", "{:?}", live.payload);
    let unconfirmed = mcp(&state, "suzaku_empty_trash", json!({}));
    assert_eq!(unconfirmed.payload["error"], "invalid_input");
    let unknown = mcp(&state, "suzaku_move_to_trash", json!({ "ids": [1] }));
    assert_eq!(unknown.payload["error"], "invalid_input");
    assert!(item_exists(&state, 3));
    let deleted = mcp(
        &state,
        "suzaku_delete_permanently",
        json!({ "item_ids": [3] }),
    );
    assert!(deleted.ok, "{:?}", deleted.payload);
    assert!(!item_exists(&state, 3));

    // Propose-only and read-only MCP modes refuse every write tool.
    for mode in ["ReadOnly", "ProposeChangeSet"] {
        let limited = state.clone().with_mcp_settings(settings_file(
            dir.path(),
            &format!(r#"{{ "mcp_write_mode": "{mode}" }}"#),
        ));
        for (tool, args) in [
            ("suzaku_move_to_trash", json!({ "item_ids": [1] })),
            ("suzaku_restore_from_trash", json!({ "item_ids": [1] })),
            ("suzaku_delete_permanently", json!({ "item_ids": [1] })),
            ("suzaku_empty_trash", json!({ "confirm": true })),
            ("suzaku_refresh_item", json!({ "item_id": 1 })),
        ] {
            let refused = mcp(&limited, tool, args);
            assert_eq!(refused.payload["error"], "forbidden", "{mode} {tool}");
        }
    }
    assert!(item_exists(&state, 1) && trashed_at(&state, 1).is_none());
}

// ---------------------------------------------------------------------------------------------
// Folders
// ---------------------------------------------------------------------------------------------

fn folder_row(state: &DaemonState, id: u32) -> Option<(String, Option<u32>, Option<String>)> {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row(
            "SELECT name, parent_id, description FROM folders WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .expect("folder row")
}

/// Inbox (1, Eagle id) > Sub (2) > Deep (3); item 1 filed in Sub.
async fn folder_daemon() -> (SocketAddr, DaemonState) {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("FOLDERINBOX"), "Inbox", None);
    seed_folder(&state, 2, None, "Sub", Some(FolderId(1)));
    seed_folder(&state, 3, None, "Deep", Some(FolderId(2)));
    seed_item(&state, 1, "ITEM00000001", "one", "jpg", &[], &[FolderId(2)]);
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    (addr, state)
}

#[tokio::test]
async fn folder_create_rename_and_update_take_eagles_bodies() {
    let (addr, state) = folder_daemon().await;
    let (status, body) = post_as(
        addr,
        "/api/folder/create",
        LOCAL,
        json!({ "folderName": "  Cosplay ", "parent": "FOLDERINBOX" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let created = &body["data"];
    for key in [
        "id",
        "name",
        "images",
        "folders",
        "modificationTime",
        "imagesMappings",
        "tags",
        "children",
        "isExpand",
    ] {
        assert!(created.get(key).is_some(), "Eagle key {key}: {created}");
    }
    assert_eq!(created["name"], "Cosplay");
    assert_eq!(created["parent"], "FOLDERINBOX");
    let id = created["id"].as_str().unwrap().to_string();
    let numeric = created["numericId"].as_u64().unwrap() as u32;

    let (status, body) = post_as(
        addr,
        "/api/folder/rename",
        LOCAL,
        json!({ "folderId": id, "newName": "Cosplay sets" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Cosplay sets");

    let (status, body) = post_as(
        addr,
        "/api/folder/update",
        LOCAL,
        json!({ "folderId": id, "newDescription": "best", "newColor": "aqua", "newIcon": "palette" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["description"], "best");
    assert_eq!(body["data"]["iconColor"], "aqua");
    assert_eq!(body["data"]["color"], "#00BCD4");
    assert_eq!(body["data"]["icon"], "palette");
    assert_eq!(
        folder_row(&state, numeric),
        Some(("Cosplay sets".into(), Some(1), Some("best".into())))
    );

    // `none` clears the colour and icon; `parent: null` moves to the top level.
    let (status, body) = post_as(
        addr,
        "/api/folder/update",
        LOCAL,
        json!({ "folderId": numeric, "newColor": "none", "newIcon": "default", "parent": null }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["color"], Value::Null);
    assert_eq!(body["data"]["icon"], Value::Null);
    assert_eq!(body["data"]["parent"], Value::Null);

    // The folder list sees the new folder.
    let response = reqwest::Client::new()
        .get(rpc_url(addr, "/api/folder/list"))
        .bearer_auth(LOCAL)
        .send()
        .await
        .unwrap();
    let list: Value = response.json().await.unwrap();
    assert!(list["data"].to_string().contains("Cosplay sets"));

    // Recent folders: the one just changed comes first.
    let response = reqwest::Client::new()
        .get(rpc_url(addr, "/api/folder/listRecent"))
        .bearer_auth(LOCAL)
        .send()
        .await
        .unwrap();
    let recent: Value = response.json().await.unwrap();
    assert_eq!(recent["data"][0]["name"], "Cosplay sets", "{recent}");
}

#[tokio::test]
async fn folder_routes_refuse_bad_input_unknown_folders_and_cycles() {
    let (addr, state) = folder_daemon().await;
    for (path, body, expected) in [
        ("/api/folder/create", json!({}), StatusCode::BAD_REQUEST),
        (
            "/api/folder/create",
            json!({ "folderName": "  " }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/folder/create",
            json!({ "folderName": "x", "parent": "NOPE" }),
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/folder/rename",
            json!({ "folderId": "NOPE", "newName": "x" }),
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/folder/update",
            json!({ "folderId": 1 }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/folder/update",
            json!({ "folderId": 1, "newColor": "teal-ish" }),
            StatusCode::BAD_REQUEST,
        ),
        // Into its own subfolder.
        (
            "/api/folder/move",
            json!({ "folderId": 1, "parent": 3 }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/folder/delete",
            json!({ "folderId": 1, "mode": "everything" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/folder/delete",
            json!({ "folderId": "NOPE" }),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, reply) = post_as(addr, path, LOCAL, body.clone()).await;
        assert_eq!(status, expected, "{path} {body}: {reply}");
    }
    assert_eq!(folder_row(&state, 1).unwrap().1, None);
    assert_eq!(folder_row(&state, 3).unwrap().1, Some(2));

    // Phones file items with item/update; they do not reshape the tree.
    let (status, _) = post_as(
        addr,
        "/api/folder/create",
        PHONE,
        json!({ "folderName": "x" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let response = reqwest::Client::new()
        .post(rpc_url(addr, "/api/folder/create"))
        .json(&json!({ "folderName": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn folder_move_and_delete_never_delete_items() {
    let (addr, state) = folder_daemon().await;
    let (status, body) = post_as(
        addr,
        "/api/folder/move",
        LOCAL,
        json!({ "folderId": 3, "parent": null, "index": 0 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(folder_row(&state, 3).unwrap().1, None);

    // Reparent (the default): Sub's children move up, its item is filed out, not deleted.
    sql(&state, "UPDATE folders SET parent_id = 2 WHERE id = 3");
    let (status, body) = post_as(addr, "/api/folder/delete", LOCAL, json!({ "folderId": 2 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["removed"], json!(["2"]));
    assert_eq!(body["data"]["itemsFiledOut"], 1);
    assert_eq!(body["data"]["subfoldersMovedUp"], 1);
    assert_eq!(body["data"]["undoable"], false);
    assert!(folder_row(&state, 2).is_none());
    assert_eq!(folder_row(&state, 3).unwrap().1, Some(1));
    assert!(item_exists(&state, 1));

    // Cascade takes the subtree.
    let (status, body) = post_as(
        addr,
        "/api/folder/delete",
        LOCAL,
        json!({ "folderId": "FOLDERINBOX", "mode": "cascade" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["removed"], json!(["FOLDERINBOX", "3"]));
    assert!(folder_row(&state, 3).is_none());
    assert!(item_exists(&state, 1));
}

#[tokio::test]
async fn folder_writes_are_refused_while_read_only_mode_is_on() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "read_only_mode": true, "mcp_write_mode": "DirectControl" }"#,
        ));
    seed_folder(&state, 1, None, "Inbox", None);
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    for (path, body) in [
        ("/api/folder/create", json!({ "folderName": "x" })),
        (
            "/api/folder/rename",
            json!({ "folderId": 1, "newName": "x" }),
        ),
        (
            "/api/folder/update",
            json!({ "folderId": 1, "newName": "x" }),
        ),
        ("/api/folder/move", json!({ "folderId": 1, "parent": null })),
        ("/api/folder/delete", json!({ "folderId": 1 })),
    ] {
        let (status, reply) = post_as(addr, path, LOCAL, body).await;
        assert_eq!(status, StatusCode::LOCKED, "{path}: {reply}");
    }
    let refused = mcp(&state, "suzaku_create_folder", json!({ "name": "x" }));
    assert_eq!(refused.payload["error"], "read_only");
    assert_eq!(folder_row(&state, 1).unwrap().0, "Inbox");
}

#[tokio::test]
async fn folder_icon_routes_enforce_read_only_locks_validation_and_expose_in_list() {
    // (a) Read-Only Mode returns 423 Locked for `newIcon` updates.
    {
        let dir = tempfile::tempdir().expect("dir");
        let state = DaemonState::open_in_memory()
            .expect("state")
            .with_mcp_settings(settings_file(
                dir.path(),
                r#"{ "read_only_mode": true, "mcp_write_mode": "DirectControl" }"#,
            ));
        seed_folder(&state, 1, None, "Inbox", None);
        let addr = spawn_router(lan_router(state.clone(), None)).await;
        let (status, reply) = post_as(
            addr,
            "/api/folder/update",
            LOCAL,
            json!({ "folderId": 1, "newIcon": "star" }),
        )
        .await;
        assert_eq!(status, StatusCode::LOCKED, "read-only newIcon: {reply}");
    }

    // (b) Locked folder returns 403 Forbidden for `newIcon` updates,
    // (c) invalid `newIcon` values return 400 Bad Request, and
    // (d) `/api/folder/create` with `"icon"` exposes `"icon"` in `/api/folder/list`.
    let (addr, state) = folder_daemon().await;
    {
        let db = state.lock_db().expect("db");
        db.conn()
            .execute(
                "UPDATE folders SET eagle_extra_json = ?1 WHERE id = 1",
                [r#"{"password":"vault-secret-hash"}"#],
            )
            .expect("lock folder 1");
    }
    state.bump_folder_rev();

    let (status, reply) = post_as(
        addr,
        "/api/folder/update",
        LOCAL,
        json!({ "folderId": 1, "newIcon": "palette" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "locked folder newIcon: {reply}"
    );

    // Create a new unlocked folder with `"icon": "palette"` and confirm `/api/folder/list` exposes it.
    let (status, created) = post_as(
        addr,
        "/api/folder/create",
        LOCAL,
        json!({ "folderName": "Moodboards", "icon": "palette" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create with icon: {created}");
    assert_eq!(created["data"]["icon"], "palette");
    let created_id = created["data"]["numericId"].as_u64().unwrap() as u32;

    let response = reqwest::Client::new()
        .get(rpc_url(addr, "/api/folder/list"))
        .bearer_auth(LOCAL)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let list: Value = response.json().await.unwrap();
    let found = list["data"]
        .as_array()
        .expect("folder list array")
        .iter()
        .find(|f| f["numericId"] == created_id)
        .expect("created folder in list");
    assert_eq!(found["icon"], "palette");

    // Invalid `newIcon` values all return 400 Bad Request.
    for bad in [
        json!(123),
        json!("star\n"),
        json!("a".repeat(65)),
        json!("../etc"),
        json!("a/b"),
        json!("<svg>"),
        json!("bad icon"),
    ] {
        let (status, reply) = post_as(
            addr,
            "/api/folder/update",
            LOCAL,
            json!({ "folderId": created_id, "newIcon": bad }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "invalid newIcon {bad} should fail with 400: {reply}"
        );
    }
}

#[test]
fn mcp_folder_tools_need_direct_control() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "mcp_write_mode": "DirectControl" }"#,
        ));
    seed_folder(&state, 1, None, "Inbox", None);
    let created = mcp(
        &state,
        "suzaku_create_folder",
        json!({ "name": "Sets", "parent": 1, "color": "pink" }),
    );
    assert!(created.ok, "{:?}", created.payload);
    let id = created.payload["numericId"].as_u64().unwrap();
    let updated = mcp(
        &state,
        "suzaku_update_folder",
        json!({ "folder_id": id, "name": "Best sets", "parent": null, "index": 0 }),
    );
    assert!(updated.ok, "{:?}", updated.payload);
    assert_eq!(updated.payload["name"], "Best sets");
    assert_eq!(updated.payload["parent"], Value::Null);
    let bad = mcp(
        &state,
        "suzaku_update_folder",
        json!({ "folder_id": id, "colour": "red" }),
    );
    assert_eq!(bad.payload["error"], "invalid_input");
    let deleted = mcp(&state, "suzaku_delete_folder", json!({ "folder_id": id }));
    assert!(deleted.ok, "{:?}", deleted.payload);
    assert!(folder_row(&state, id as u32).is_none());

    let limited = state.clone().with_mcp_settings(settings_file(
        dir.path(),
        r#"{ "mcp_write_mode": "ProposeChangeSet" }"#,
    ));
    for (tool, args) in [
        ("suzaku_create_folder", json!({ "name": "x" })),
        (
            "suzaku_update_folder",
            json!({ "folder_id": 1, "name": "x" }),
        ),
        ("suzaku_delete_folder", json!({ "folder_id": 1 })),
    ] {
        assert_eq!(
            mcp(&limited, tool, args).payload["error"],
            "forbidden",
            "{tool}"
        );
    }
    assert!(folder_row(&state, 1).is_some());
}

// ---------------------------------------------------------------------------------------------
// Tags, tag groups, library history
// ---------------------------------------------------------------------------------------------

fn tags_text(state: &DaemonState, item: u32) -> String {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row("SELECT tags_text FROM items WHERE id = ?1", [item], |r| {
            r.get(0)
        })
        .expect("item row")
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
            |r| r.get(0),
        )
        .expect("item row")
}

fn tag_group_of(state: &DaemonState, tag: &str) -> Option<Option<i64>> {
    state
        .db
        .lock()
        .expect("lock db")
        .conn()
        .query_row("SELECT group_id FROM tags WHERE name = ?1", [tag], |r| {
            r.get(0)
        })
        .optional()
        .expect("tag row")
}

/// Item 1: cat, maid. Item 2: kitty, maid. Item 3: dog.
fn tag_state() -> DaemonState {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_item(
        &state,
        1,
        "TAGITEM00001",
        "one",
        "jpg",
        &["cat", "maid"],
        &[],
    );
    seed_item(
        &state,
        2,
        "TAGITEM00002",
        "two",
        "jpg",
        &["kitty", "maid"],
        &[],
    );
    seed_item(&state, 3, "TAGITEM00003", "three", "jpg", &["dog"], &[]);
    sql(
        &state,
        "UPDATE items SET tags_text = (SELECT group_concat(name, ' ') FROM (
             SELECT t.name AS name FROM item_tags it JOIN tags t ON t.id = it.tag_id
             WHERE it.item_id = items.id ORDER BY t.name)), modified_at_ms = 5",
    );
    state
}

#[tokio::test]
async fn tag_rename_and_merge_take_eagles_bodies_and_refresh_items() {
    let state = tag_state();
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Eagle's tag_update shape.
    let (status, body) = post_as(
        addr,
        "/api/tag/rename",
        LOCAL,
        json!({ "tags": [{ "oldName": "dog", "newName": "Doggo" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tags"][0]["items"], 1);
    assert_eq!(body["data"]["undoable"], false);
    assert_eq!(tags_text(&state, 3), "Doggo");
    assert!(modified_at(&state, 3) > 5);
    assert_eq!(
        modified_at(&state, 1),
        5,
        "items without the tag keep their time"
    );

    // A change of case is a rename; another tag's name is a conflict, and nothing changes.
    let (status, body) = post_as(
        addr,
        "/api/tag/rename",
        LOCAL,
        json!({ "name": "Doggo", "newName": "doggo" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post_as(
        addr,
        "/api/tag/rename",
        LOCAL,
        json!({ "tags": [
            { "oldName": "doggo", "newName": "hound" },
            { "oldName": "cat", "newName": "MAID" }
        ] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(tags_text(&state, 3), "doggo", "the batch is all or nothing");

    // Eagle's tag_merge shape: kitty folds into cat.
    let (status, body) = post_as(
        addr,
        "/api/tag/merge",
        LOCAL,
        json!({ "operations": [{ "source": "kitty", "target": "cat" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["operations"][0],
        json!({ "source": "kitty", "target": "cat", "items": 1, "renamed": false })
    );
    assert_eq!(tags_text(&state, 2), "cat maid");
    assert!(tag_group_of(&state, "kitty").is_none(), "source is deleted");

    // A target no tag has yet renames the source.
    let (status, body) = post_as(
        addr,
        "/api/tag/merge",
        LOCAL,
        json!({ "source": "cat", "target": "feline" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["operations"][0]["renamed"], true);
    assert_eq!(body["data"]["operations"][0]["items"], 2);
    assert_eq!(tags_text(&state, 1), "feline maid");

    for (path, body, expected) in [
        (
            "/api/tag/rename",
            json!({ "newName": "x" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/tag/rename",
            json!({ "name": "nope", "newName": "x" }),
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/tag/merge",
            json!({ "source": "maid", "target": "MAID" }),
            StatusCode::BAD_REQUEST,
        ),
        // One unknown source and the earlier operation is rolled back too.
        (
            "/api/tag/merge",
            json!({ "operations": [
                { "source": "maid", "target": "feline" },
                { "source": "nope", "target": "feline" }
            ] }),
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/tag/merge",
            json!({ "operations": [] }),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, reply) = post_as(addr, path, LOCAL, body.clone()).await;
        assert_eq!(status, expected, "{path} {body}: {reply}");
    }
    assert!(tag_group_of(&state, "maid").is_some());
    assert_eq!(tags_text(&state, 2), "feline maid");

    // Phones tag items; they do not rename the vocabulary.
    let (status, _) = post_as(
        addr,
        "/api/tag/rename",
        PHONE,
        json!({ "name": "maid", "newName": "x" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn tag_groups_are_created_updated_listed_and_deleted() {
    let state = tag_state();
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let (status, body) = post_as(
        addr,
        "/api/tag/group/create",
        LOCAL,
        json!({ "name": "Animals", "color": "green", "tags": ["cat", "kitty"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let group = body["data"].clone();
    assert_eq!(group["name"], "Animals");
    assert_eq!(group["color"], "#4caf50");
    assert_eq!(group["tags"], json!(["cat", "kitty"]));
    let id = group["id"].as_str().unwrap().to_string();

    let (status, body) = post_as(
        addr,
        "/api/tag/group/create",
        LOCAL,
        json!({ "name": "animals" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, body) = post_as(
        addr,
        "/api/tag/group/update",
        LOCAL,
        json!({ "groupId": id, "newName": "Pets", "color": "#112233",
                "addTags": ["dog"], "removeTags": ["cat", "maid"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"],
        json!({ "id": id, "name": "Pets", "color": "#112233", "tags": ["dog", "kitty"] })
    );
    assert_eq!(tag_group_of(&state, "cat"), Some(None));

    // An unknown tag fails the whole update.
    let (status, body) = post_as(
        addr,
        "/api/tag/group/update",
        LOCAL,
        json!({ "name": "Pets", "newName": "Beasts", "addTags": ["nope"] }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = post_as(
        addr,
        "/api/tag/group/update",
        LOCAL,
        json!({ "name": "Nope", "newName": "x" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = post_as(
        addr,
        "/api/tag/group/update",
        LOCAL,
        json!({ "name": "Pets", "color": "teal-ish" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Any paired caller may read the groups; only the local one changes them.
    let (status, body) = get_authed_json(addr, "/api/tag/groups", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"][0]["name"], "Pets");
    assert_eq!(body["data"][0]["tags"], json!(["dog", "kitty"]));
    let (status, _) = post_as(
        addr,
        "/api/tag/group/delete",
        PHONE,
        json!({ "name": "Pets" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = post_as(
        addr,
        "/api/tag/group/delete",
        LOCAL,
        json!({ "name": "pets" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"],
        json!({ "deleted": "Pets", "ungroupedTags": 2, "undoable": false })
    );
    assert_eq!(
        tag_group_of(&state, "dog"),
        Some(None),
        "tags stay, ungrouped"
    );
    let (_, body) = get_authed_json(addr, "/api/tag/groups", LOCAL).await;
    assert_eq!(body["data"], json!([]));
}

#[tokio::test]
async fn library_history_lists_the_desktops_recent_libraries_for_the_local_caller() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "recent_libraries": ["/data/Cosplay.library", "/data/Old.library"] }"#,
        ));
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let (status, body) = get_authed_json(addr, "/api/library/history", LOCAL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"],
        json!(["/data/Cosplay.library", "/data/Old.library"])
    );
    let (status, _) = get_authed_json(addr, "/api/library/history", PHONE).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A loopback caller without the per-run token is not the trusted one either.
    let loopback = spawn_daemon_with(state.clone()).await;
    let (status, body) = get_json(loopback, "/api/library/history").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // No settings (a headless daemon): an empty history.
    let bare = DaemonState::open_in_memory().expect("state");
    let addr = spawn_router(lan_router(bare, None)).await;
    let (status, body) = get_authed_json(addr, "/api/library/history", LOCAL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"], json!([]));
}

#[tokio::test]
async fn tag_writes_are_refused_while_read_only_mode_is_on() {
    let dir = tempfile::tempdir().expect("dir");
    let state = tag_state().with_mcp_settings(settings_file(
        dir.path(),
        r#"{ "read_only_mode": true, "mcp_write_mode": "DirectControl" }"#,
    ));
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    for (path, body) in [
        ("/api/tag/rename", json!({ "name": "dog", "newName": "x" })),
        (
            "/api/tag/merge",
            json!({ "source": "kitty", "target": "cat" }),
        ),
        ("/api/tag/group/create", json!({ "name": "x" })),
        (
            "/api/tag/group/update",
            json!({ "name": "x", "newName": "y" }),
        ),
        ("/api/tag/group/delete", json!({ "name": "x" })),
    ] {
        let (status, reply) = post_as(addr, path, LOCAL, body).await;
        assert_eq!(status, StatusCode::LOCKED, "{path}: {reply}");
    }
    let refused = mcp(
        &state,
        "suzaku_rename_tag",
        json!({ "tag": "dog", "new_name": "x" }),
    );
    assert_eq!(refused.payload["error"], "read_only");
    assert_eq!(tags_text(&state, 3), "dog");
}

#[test]
fn mcp_tag_tools_need_direct_control() {
    let dir = tempfile::tempdir().expect("dir");
    let state = tag_state().with_mcp_settings(settings_file(
        dir.path(),
        r#"{ "mcp_write_mode": "DirectControl" }"#,
    ));
    let renamed = mcp(
        &state,
        "suzaku_rename_tag",
        json!({ "tag": "dog", "new_name": "hound" }),
    );
    assert!(renamed.ok, "{:?}", renamed.payload);
    assert_eq!(tags_text(&state, 3), "hound");
    let clash = mcp(
        &state,
        "suzaku_rename_tag",
        json!({ "tag": "hound", "new_name": "cat" }),
    );
    assert_eq!(clash.payload["error"], "conflict", "{:?}", clash.payload);
    let merged = mcp(
        &state,
        "suzaku_merge_tags",
        json!({ "source": "kitty", "target": "cat" }),
    );
    assert!(merged.ok, "{:?}", merged.payload);
    assert_eq!(tags_text(&state, 2), "cat maid");

    let created = mcp(
        &state,
        "suzaku_create_tag_group",
        json!({ "name": "Animals", "tags": ["cat"] }),
    );
    assert!(created.ok, "{:?}", created.payload);
    let updated = mcp(
        &state,
        "suzaku_update_tag_group",
        json!({ "group": "Animals", "add_tags": ["hound"], "color": "blue" }),
    );
    assert!(updated.ok, "{:?}", updated.payload);
    assert_eq!(updated.payload["tags"], json!(["cat", "hound"]));
    let bad = mcp(
        &state,
        "suzaku_update_tag_group",
        json!({ "group": "Animals", "addTags": ["maid"] }),
    );
    assert_eq!(bad.payload["error"], "invalid_input");
    let deleted = mcp(
        &state,
        "suzaku_delete_tag_group",
        json!({ "group": "Animals" }),
    );
    assert!(deleted.ok, "{:?}", deleted.payload);
    assert_eq!(tag_group_of(&state, "cat"), Some(None));

    let limited = state.clone().with_mcp_settings(settings_file(
        dir.path(),
        r#"{ "mcp_write_mode": "ProposeChangeSet" }"#,
    ));
    for (tool, args) in [
        (
            "suzaku_rename_tag",
            json!({ "tag": "cat", "new_name": "x" }),
        ),
        (
            "suzaku_merge_tags",
            json!({ "source": "cat", "target": "maid" }),
        ),
        ("suzaku_create_tag_group", json!({ "name": "x" })),
        (
            "suzaku_update_tag_group",
            json!({ "group": "x", "name": "y" }),
        ),
        ("suzaku_delete_tag_group", json!({ "group": "x" })),
    ] {
        assert_eq!(
            mcp(&limited, tool, args).payload["error"],
            "forbidden",
            "{tool}"
        );
    }
    assert_eq!(tags_text(&state, 1), "cat maid");
}

// ---------------------------------------------------------------------------------------------
// Smart Folders
// ---------------------------------------------------------------------------------------------

fn stored_presets(state: &DaemonState) -> Vec<Value> {
    phoenix_eagle::smart_folders::read_presets(state.db.lock().expect("lock db").conn())
        .expect("presets")
}

fn preset_ids(state: &DaemonState) -> Vec<String> {
    stored_presets(state)
        .iter()
        .map(|p| p["id"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn smart_folders_take_eagle_conditions_and_keep_the_built_ins() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, None, "Inbox", None);
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Nothing saved yet: the list is the desktop's built-ins.
    let (status, body) = get_authed_json(addr, "/api/smartFolder/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let built_ins = body["data"].as_array().unwrap().len();
    assert_eq!(built_ins, 3, "{body}");

    // Eagle's shape: an AND group with one rule Suzaku cannot express (dropped, reported).
    let (status, body) = post_as(
        addr,
        "/api/smartFolder/create",
        LOCAL,
        json!({ "name": "Fives in Inbox", "conditions": [{ "match": "AND", "rules": [
            { "property": "rating", "method": "equal", "value": 5 },
            { "property": "folders", "method": "union", "value": ["1"] },
            { "property": "bogus", "method": "equal", "value": 1 }
        ]}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let preset = body["data"]["smartFolder"].clone();
    let id = preset["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("api-"), "{id}");
    assert_eq!(preset["name"], "Fives in Inbox");
    assert_eq!(
        body["data"]["droppedRules"].as_array().unwrap().len(),
        1,
        "{body}"
    );
    // Saving the first preset keeps the built-ins the desktop showed.
    assert_eq!(preset_ids(&state).len(), built_ins + 1);
    assert_eq!(preset_ids(&state)[built_ins], id);

    // Rename only: the rules stay. New conditions replace them.
    let (status, body) = post_as(
        addr,
        "/api/smartFolder/update",
        LOCAL,
        json!({ "id": id, "name": "Best of Inbox" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let renamed = body["data"]["smartFolder"].clone();
    assert_eq!(renamed["name"], "Best of Inbox");
    let mut same_rules = renamed.clone();
    same_rules["name"] = preset["name"].clone();
    assert_eq!(same_rules, preset);
    let (status, body) = post_as(
        addr,
        "/api/smartFolder/update",
        LOCAL,
        json!({ "id": "best of inbox", "conditions": [{ "rules": [
            { "property": "tags", "method": "union", "value": ["maid"] }
        ]}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["smartFolder"]["id"], json!(id));
    assert_eq!(body["data"]["smartFolder"]["name"], "Best of Inbox");
    assert_ne!(body["data"]["smartFolder"], renamed);

    for (path, body, expected) in [
        (
            "/api/smartFolder/create",
            json!({ "name": "x" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/smartFolder/create",
            json!({ "name": "x", "conditions": [{ "rules": [
                { "property": "bogus", "method": "equal", "value": 1 }
            ]}]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/smartFolder/create",
            json!({ "name": "x", "conditions": "rating = 5" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/smartFolder/update",
            json!({ "id": id }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/smartFolder/update",
            json!({ "id": "nope", "name": "x" }),
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/smartFolder/delete",
            json!({ "id": "nope" }),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, reply) = post_as(addr, path, LOCAL, body.clone()).await;
        assert_eq!(status, expected, "{path} {body}: {reply}");
    }
    assert_eq!(preset_ids(&state).len(), built_ins + 1);

    let (status, body) = post_as(addr, "/api/smartFolder/delete", LOCAL, json!({ "id": id })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["deleted"]["name"], "Best of Inbox");
    assert_eq!(body["data"]["undoable"], false);
    assert!(!preset_ids(&state).contains(&id));
    assert_eq!(preset_ids(&state).len(), built_ins);
}

#[tokio::test]
async fn paired_phone_can_sync_native_and_eagle_smart_folders_including_other_media() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("EAGLE_DOCS"), "Docs", None);
    seed_item(&state, 1, "IMG000000001", "photo", "jpg", &[], &[]);
    seed_item(&state, 2, "DOC000000002", "manual", "pdf", &[], &[]);
    sql(&state, "UPDATE items SET kind = 'other' WHERE id = 2");
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Unauthenticated callers are still rejected on write routes.
    let (status, _) = post_json(
        addr,
        "/api/smartFolder/create",
        json!({ "name": "Anon", "kinds": ["other"] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Paired phone creates a native Suzaku preset filtering `other` media + rich predicates.
    let (status, body) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({
            "name": "Other Docs",
            "min_rating": 3,
            "unseen_only": true,
            "favourites_only": false,
            "kinds": ["other"],
            "orientation": null,
            "color": "neutral",
            "extensions": [".PDF", "zip"],
            "tags": ["Manual", "Ref"],
            "excluded_tags": ["Archive"],
            "tags_any": true,
            "search_query": "guide",
            "extra": {
                "folders": ["EAGLE_DOCS"],
                "rating_set": 16,
                "added": { "preset": "Custom", "from_ms": 1000, "to_ms": 5000 },
                "scope": { "name": true, "folder_name": true, "folder_description": false, "extension": false, "tags": false, "url": false, "notes": false }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["droppedRules"], json!([]));
    let created = body["data"]["smartFolder"].clone();
    let native_id = created["id"].as_str().unwrap().to_string();
    assert!(native_id.starts_with("api-"), "{native_id}");
    assert_eq!(created["name"], "Other Docs");
    assert_eq!(created["kinds"], json!(["other"]));
    assert_eq!(created["color"], "monochrome");
    assert_eq!(created["extensions"], json!(["pdf", "zip"]));
    assert_eq!(created["tags"], json!(["Manual", "Ref"]));
    assert_eq!(created["excluded_tags"], json!(["Archive"]));
    assert_eq!(created["tags_any"], true);
    assert_eq!(created["min_rating"], 3);
    assert_eq!(created["unseen_only"], true);
    assert_eq!(created["search_query"], "guide");
    assert_eq!(created["extra"]["folders"], json!([1]));
    assert_eq!(created["extra"]["rating_set"], 16);
    assert_eq!(created["extra"]["added"]["preset"], "Custom");
    assert_eq!(created["extra"]["scope"]["folder_name"], true);

    // Paired phone can also create using mobile's `query` (CollectionQuery) shape.
    let (status, body) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({
            "name": "Unrated Other",
            "query": {
                "base": { "kind": "folder", "folderId": "EAGLE_DOCS", "recursive": true },
                "kinds": ["other"],
                "rating": { "mode": "exact", "stars": 0 },
                "colorFamily": "neutral",
                "tagFilter": { "include": ["Manual"], "exclude": ["Old"], "rule": "and" },
                "dateFromMs": 2000,
                "dateToMs": 4999
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let query_id = body["data"]["smartFolder"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(body["data"]["smartFolder"]["kinds"], json!(["other"]));
    assert_eq!(body["data"]["smartFolder"]["color"], "monochrome");
    assert_eq!(body["data"]["smartFolder"]["extra"]["folders"], json!([1]));
    assert_eq!(body["data"]["smartFolder"]["extra"]["rating_set"], 1);
    assert_eq!(body["data"]["smartFolder"]["extra"]["added"]["to_ms"], 5000);

    // Paired phone can update native fields and keep the preset id.
    let (status, body) = post_as(
        addr,
        "/api/smartFolder/update",
        PHONE,
        json!({
            "id": native_id,
            "name": "Other + Video",
            "kinds": ["other", "video"],
            "extensions": ["pdf"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["smartFolder"]["id"], native_id);
    assert_eq!(body["data"]["smartFolder"]["name"], "Other + Video");
    assert_eq!(
        body["data"]["smartFolder"]["kinds"],
        json!(["other", "video"])
    );
    assert_eq!(body["data"]["smartFolder"]["extensions"], json!(["pdf"]));

    // Paired phone can also create and update using Eagle `conditions`.
    let (status, body) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({
            "name": "Eagle Five Stars",
            "conditions": [{ "match": "AND", "rules": [
                { "property": "rating", "method": "equal", "value": 5 }
            ]}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let eagle_id = body["data"]["smartFolder"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Validation errors on native payloads return 400 without modifying stored presets.
    for (path, payload) in [
        (
            "/api/smartFolder/create",
            json!({ "name": "Bad kind", "kinds": ["audio"] }),
        ),
        (
            "/api/smartFolder/create",
            json!({
                "name": "Both",
                "kinds": ["other"],
                "conditions": [{ "rules": [{ "property": "rating", "method": "equal", "value": 5 }] }]
            }),
        ),
        (
            "/api/smartFolder/create",
            json!({ "name": "Bad folder", "extra": { "folders": [999] } }),
        ),
        (
            "/api/smartFolder/create",
            json!({ "name": "Bad rating", "min_rating": 7 }),
        ),
        (
            "/api/smartFolder/create",
            json!({ "name": "Bad extra", "extra": { "unknown_key": 1 } }),
        ),
        (
            "/api/smartFolder/create",
            json!({ "name": "Trash scope", "query": { "base": { "kind": "trash" } } }),
        ),
    ] {
        let (status, reply) = post_as(addr, path, PHONE, payload.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {payload}: {reply}");
    }

    // List reflects all synced presets (3 built-ins + 3 phone-created).
    let (status, list_body) = get_authed_json(addr, "/api/smartFolder/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{list_body}");
    assert_eq!(list_body["data"].as_array().unwrap().len(), 6);

    // Server-side DSL evaluation supports `kind:other` for smart folder queries.
    let (status, items_body) =
        get_authed_json(addr, "/api/item/list?dsl=kind%3Aother", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{items_body}");
    let ids: Vec<&str> = items_body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["DOC000000002"]);

    // Paired phone can delete the presets it created.
    for id in [&native_id, &query_id, &eagle_id] {
        let (status, body) =
            post_as(addr, "/api/smartFolder/delete", PHONE, json!({ "id": id })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["undoable"], false);
        assert!(!preset_ids(&state).contains(id));
    }
    assert_eq!(preset_ids(&state).len(), 3);
}

#[tokio::test]
async fn smart_folder_validation_enforces_custom_color_unknown_keys_limits_and_rename_preservation()
{
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("EAGLE_DOCS"), "Docs", None);
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. Valid `extra.custom_color` + rich `extra` fields round-trip intact through list & rename-only update.
    let (status, body) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({
            "preset": {
                "name": "Rich Preset",
                "kinds": ["other"],
                "tags": ["Ref"],
                "tag_untagged": true,
                "oklab_bins": [3, 9],
                "extra": {
                    "folders": [1],
                    "rating_set": 32,
                    "custom_color": { "r": 12, "g": 34, "b": 56, "tolerance": 25 },
                    "size_bytes": { "min": 100, "max": 5000 },
                    "width": { "min": 640, "max": 3840 },
                    "height": { "min": 480, "max": 2160 },
                    "duration_ms": { "min": 1000, "max": 60000 },
                    "ratio": { "min": 1.5, "max": 2.5 },
                    "has_url": true,
                    "url_text": "example.com",
                    "has_note": true,
                    "note_text": "draft"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["data"]["smartFolder"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        body["data"]["smartFolder"]["extra"]["custom_color"],
        json!({ "r": 12, "g": 34, "b": 56, "tolerance": 25 })
    );

    // Rename-only update with `{id, name}` preserves all rules, `tag_untagged`, `oklab_bins`, and `extra`.
    let (status, renamed) = post_as(
        addr,
        "/api/smartFolder/update",
        PHONE,
        json!({ "id": id, "name": "Renamed Rich Preset" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    let sf = &renamed["data"]["smartFolder"];
    assert_eq!(sf["name"], "Renamed Rich Preset");
    assert_eq!(sf["kinds"], json!(["other"]));
    assert_eq!(sf["tags"], json!(["Ref"]));
    assert_eq!(sf["tag_untagged"], true);
    assert_eq!(sf["oklab_bins"], json!([3, 9]));
    assert_eq!(
        sf["extra"]["custom_color"],
        json!({ "r": 12, "g": 34, "b": 56, "tolerance": 25 })
    );
    assert_eq!(sf["extra"]["folders"], json!([1]));
    assert_eq!(sf["extra"]["rating_set"], 32);
    assert_eq!(sf["extra"]["url_text"], "example.com");
    assert_eq!(sf["extra"]["note_text"], "draft");

    // Wrapper rename-only `{id, preset: {name}}` also honors wrapper name without wiping rules.
    let (status, wrapped_rename) = post_as(
        addr,
        "/api/smartFolder/update",
        PHONE,
        json!({ "id": id, "preset": { "name": "Wrapper Renamed" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{wrapped_rename}");
    assert_eq!(
        wrapped_rename["data"]["smartFolder"]["name"],
        "Wrapper Renamed"
    );
    assert_eq!(
        wrapped_rename["data"]["smartFolder"]["extra"]["custom_color"],
        json!({ "r": 12, "g": 34, "b": 56, "tolerance": 25 })
    );

    // Stored list preserves the entire `extra` object intact for desktop deserialization.
    let (status, list_body) = get_authed_json(addr, "/api/smartFolder/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{list_body}");
    let stored = list_body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .expect("stored preset");
    assert_eq!(
        stored["extra"]["size_bytes"],
        json!({ "min": 100, "max": 5000 })
    );
    assert_eq!(
        stored["extra"]["custom_color"],
        json!({ "r": 12, "g": 34, "b": 56, "tolerance": 25 })
    );

    // 2. Invalid `custom_color`, unknown keys, missing `query.base`, and field length/list limits -> 400.
    let too_long_name = "a".repeat(201);
    let too_long_text = "x".repeat(1025);
    let too_many_tags: Vec<String> = (0..257).map(|i| format!("t{i}")).collect();
    let too_many_bins: Vec<u8> = (0..257).map(|i| (i % 128) as u8).collect();
    for payload in [
        json!({ "name": "Empty color", "extra": { "custom_color": {} } }),
        json!({ "name": "Bad R", "extra": { "custom_color": { "r": 300, "g": 0, "b": 0, "tolerance": 10 } } }),
        json!({ "name": "Bad tol", "extra": { "custom_color": { "r": 0, "g": 0, "b": 0, "tolerance": 101 } } }),
        json!({ "name": "Extra color key", "extra": { "custom_color": { "r": 0, "g": 0, "b": 0, "tolerance": 10, "a": 1 } } }),
        json!({ "name": "Unknown top key", "kinds": ["other"], "bogus": true }),
        json!({ "preset": { "name": "Unknown wrap key", "kinds": ["other"], "bogus": 1 } }),
        json!({ "name": "Missing base", "query": { "rating": { "mode": "min", "stars": 4 } } }),
        json!({ "name": "Unknown query key", "query": { "base": { "kind": "all" }, "bogus": 1 } }),
        json!({ "name": too_long_name, "kinds": ["other"] }),
        json!({ "name": "Long search", "search_query": too_long_text }),
        json!({ "name": "Long note", "extra": { "note_text": too_long_text } }),
        json!({ "name": "Long url", "extra": { "url_text": too_long_text } }),
        json!({ "name": "Too many tags", "tags": too_many_tags }),
        json!({ "name": "Too many bins", "oklab_bins": too_many_bins }),
    ] {
        let (status, reply) =
            post_as(addr, "/api/smartFolder/create", PHONE, payload.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}: {reply}");
    }

    // 3. Request body > 64 KiB is rejected with 413 PAYLOAD_TOO_LARGE.
    let huge_body = format!(
        r#"{{"name":"Huge","search_query":"{}"}}"#,
        "z".repeat(65 * 1024)
    );
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/api/smartFolder/create"))
        .header("Authorization", format!("Bearer {PHONE}"))
        .header("Content-Type", "application/json")
        .body(huge_body)
        .send()
        .await
        .expect("send huge request");
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 4. Max preset count (200) is enforced on create with 400.
    let mut seeded: Vec<Value> = (0..200)
        .map(|i| json!({ "id": format!("p-{i}"), "name": format!("Preset {i}"), "kinds": ["other"] }))
        .collect();
    phoenix_eagle::smart_folders::write_presets(state.db.lock().expect("lock db").conn(), &seeded)
        .expect("seed 200 presets");
    let (status, reply) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({ "name": "Overflow", "kinds": ["other"] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
    seeded.pop();
    phoenix_eagle::smart_folders::write_presets(state.db.lock().expect("lock db").conn(), &seeded)
        .expect("seed 199 presets");
    let (status, reply) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({ "name": "Slot 200", "kinds": ["other"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

#[tokio::test]
async fn smart_folder_writes_are_refused_while_read_only_mode_is_on() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "read_only_mode": true, "mcp_write_mode": "DirectControl" }"#,
        ));
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let rules = json!([{ "rules": [{ "property": "rating", "method": "equal", "value": 5 }] }]);
    for (path, body) in [
        (
            "/api/smartFolder/create",
            json!({ "name": "x", "conditions": rules }),
        ),
        (
            "/api/smartFolder/create",
            json!({ "name": "x", "kinds": ["other"] }),
        ),
        (
            "/api/smartFolder/update",
            json!({ "id": "top-rated", "name": "x" }),
        ),
        ("/api/smartFolder/delete", json!({ "id": "top-rated" })),
    ] {
        for token in [LOCAL, PHONE] {
            let (status, reply) = post_as(addr, path, token, body.clone()).await;
            assert_eq!(status, StatusCode::LOCKED, "{path} ({token}): {reply}");
        }
    }
    let refused = mcp(
        &state,
        "suzaku_delete_smart_folder",
        json!({ "id": "top-rated" }),
    );
    assert_eq!(refused.payload["error"], "read_only");
    assert!(preset_ids(&state).contains(&"top-rated".to_string()));
}

#[test]
fn mcp_smart_folder_tools_need_direct_control() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "mcp_write_mode": "DirectControl" }"#,
        ));
    let created = mcp(
        &state,
        "suzaku_create_smart_folder",
        json!({ "name": "Maids", "conditions": [{ "rules": [
            { "property": "tags", "method": "union", "value": ["maid"] }
        ]}]}),
    );
    assert!(created.ok, "{:?}", created.payload);
    let id = created.payload["smartFolder"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let updated = mcp(
        &state,
        "suzaku_update_smart_folder",
        json!({ "id": id, "name": "Maid sets" }),
    );
    assert!(updated.ok, "{:?}", updated.payload);
    let bad = mcp(
        &state,
        "suzaku_update_smart_folder",
        json!({ "id": id, "rules": [] }),
    );
    assert_eq!(bad.payload["error"], "invalid_input");
    let deleted = mcp(&state, "suzaku_delete_smart_folder", json!({ "id": id }));
    assert!(deleted.ok, "{:?}", deleted.payload);
    assert!(!preset_ids(&state).contains(&id));

    let limited = state.clone().with_mcp_settings(settings_file(
        dir.path(),
        r#"{ "mcp_write_mode": "ProposeChangeSet" }"#,
    ));
    for (tool, args) in [
        (
            "suzaku_create_smart_folder",
            json!({ "name": "x", "conditions": [] }),
        ),
        (
            "suzaku_update_smart_folder",
            json!({ "id": "top-rated", "name": "x" }),
        ),
        ("suzaku_delete_smart_folder", json!({ "id": "top-rated" })),
    ] {
        assert_eq!(
            mcp(&limited, tool, args).payload["error"],
            "forbidden",
            "{tool}"
        );
    }
}

#[tokio::test]
async fn bulk_trash_restore_undo_and_concurrent_add_from_paths_preserve_order_and_timestamps() {
    let data = tempfile::tempdir().expect("data dir");
    let src = tempfile::tempdir().expect("source dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    for id in 1..=25u32 {
        seed_item(
            &state,
            id,
            &format!("BULKT{id:07}"),
            &format!("item-{id}"),
            "jpg",
            &[],
            &[],
        );
    }
    sql(
        &state,
        "UPDATE items SET trashed_at_ms = 42 WHERE id IN (3, 19);",
    );
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    let all_ids: Vec<String> = (1..=25u32).map(|id| format!("BULKT{id:07}")).collect();
    let (status, trashed) = post_as(
        addr,
        "/api/item/moveToTrash",
        PHONE,
        json!({ "itemIds": all_ids }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{trashed}");
    assert_eq!(trashed["data"]["trashed"].as_array().unwrap().len(), 23);
    assert_eq!(
        trashed["data"]["alreadyTrashed"],
        json!(["BULKT0000003", "BULKT0000019"])
    );
    let trash_cs = trashed["data"]["changeSetId"].clone();

    let (status, restored) = post_as(
        addr,
        "/api/item/restoreFromTrash",
        PHONE,
        json!({ "itemIds": ["BULKT0000003", "BULKT0000005", "BULKT0000019"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(
        restored["data"]["restored"],
        json!(["BULKT0000003", "BULKT0000005", "BULKT0000019"])
    );
    assert_eq!(trashed_at(&state, 3), None);
    assert_eq!(trashed_at(&state, 19), None);

    // Undoing the batched restore puts back the exact prior trashed_at_ms (42 for 3 & 19).
    let (status, undone_restore) = post_as(
        addr,
        "/api/changeset/undo",
        PHONE,
        json!({ "changeSetId": restored["data"]["changeSetId"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone_restore}");
    assert_eq!(trashed_at(&state, 3), Some(42));
    assert_eq!(trashed_at(&state, 19), Some(42));
    assert!(trashed_at(&state, 5).is_some());

    // Undoing the batched moveToTrash restores the 23 items and leaves 3 & 19 trashed at 42.
    let (status, undone_trash) = post_as(
        addr,
        "/api/changeset/undo",
        PHONE,
        json!({ "changeSetId": trash_cs }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone_trash}");
    assert_eq!(trashed_at(&state, 1), None);
    assert_eq!(trashed_at(&state, 25), None);
    assert_eq!(trashed_at(&state, 3), Some(42));
    assert_eq!(trashed_at(&state, 19), Some(42));

    // Concurrent addFromPaths (12 distinct PNGs > 4 CAPTURES permits) preserves exact input order.
    let mut path_items = Vec::new();
    for idx in 0..12u32 {
        let p = src.path().join(format!("batch-{idx:02}.png"));
        fs::write(&p, png_bytes(16 + idx, 16)).expect("write png");
        path_items.push(json!({
            "path": p.to_string_lossy(),
            "name": format!("batch-name-{idx:02}"),
        }));
    }
    let (status, imported) = post_as(
        addr,
        "/api/item/addFromPaths",
        LOCAL,
        json!({ "items": path_items }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    let arr = imported["data"].as_array().expect("results array");
    assert_eq!(arr.len(), 12);
    for (idx, entry) in arr.iter().enumerate() {
        assert_eq!(entry["status"], "success", "index {idx}: {entry}");
        assert_eq!(
            entry["data"]["name"],
            format!("batch-name-{idx:02}"),
            "index {idx} order mismatch"
        );
        assert_eq!(entry["data"]["width"], 16 + idx as u32);
    }
}

#[tokio::test]
async fn svg_ingest_probes_palette_and_locked_eagle_folders_hide_items_and_counts() {
    let data = tempfile::tempdir().expect("data dir");
    let src = tempfile::tempdir().expect("src dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());

    seed_folder(&state, 1, None, "Public", None);
    seed_folder(&state, 2, None, "Client NDA", None);
    seed_folder(&state, 3, None, "Sub NDA", Some(FolderId(2)));
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"secret\",\"passwordTips\":\"NDA code\"}' WHERE id = 2;",
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let svg_path = src.path().join("logo.svg");
    let svg_doc = format!(
        "<svg xmlns=\"{}://www.w3.org/2000/svg\" width=\"96\" height=\"48\" viewBox=\"0 0 96 48\">\
           <rect width=\"96\" height=\"48\" fill=\"rgb(220,38,38)\"/>\
         </svg>",
        "http"
    );
    fs::write(&svg_path, svg_doc.as_bytes()).expect("write svg");

    let (status, added_public) = post_as(
        addr,
        "/api/item/addFromPath",
        LOCAL,
        json!({ "path": svg_path.to_string_lossy(), "name": "brand-logo", "folderId": "1" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added_public}");
    assert_eq!(added_public["data"]["width"], 96);
    assert_eq!(added_public["data"]["height"], 48);
    assert!(
        !added_public["data"]["palettes"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    seed_item(
        &state,
        50,
        "NDA00001",
        "secret-doc",
        "png",
        &[],
        &[FolderId(2)],
    );
    seed_item(
        &state,
        51,
        "NDA00002",
        "sub-secret",
        "png",
        &[],
        &[FolderId(3)],
    );

    let (status, list_body) = get_authed_json(addr, "/api/item/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{list_body}");
    let items = list_body["data"].as_array().expect("items");
    assert_eq!(
        items.len(),
        1,
        "locked folder items must stay hidden: {items:?}"
    );
    assert_eq!(items[0]["name"], "brand-logo");

    let (status, folders_body) = get_authed_json(addr, "/api/folder/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{folders_body}");
    let folders = folders_body["data"].as_array().expect("folders");
    let nda = folders.iter().find(|f| f["name"] == "Client NDA").unwrap();
    assert_eq!(nda["isLocked"], true);
    assert_eq!(nda["isPasswordProtected"], true);
    assert_eq!(nda["passwordTips"], "NDA code");
    assert_eq!(nda["itemCount"], 0);
    assert_eq!(nda["recursiveItemCount"], 0);
    assert!(nda["coverItemId"].is_null());
}

#[tokio::test]
async fn locked_folders_are_enforced_across_delta_media_mutations_mcp_and_session_unlock() {
    use crate::mcp::dispatch_mcp_tool_with_state;
    use sha2::Digest as _;

    async fn get_authed(addr: SocketAddr, path: &str, token: &str) -> (StatusCode, Vec<u8>) {
        let response = reqwest::Client::new()
            .get(rpc_url(addr, path))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("authed request");
        let status = response.status();
        let bytes = response.bytes().await.expect("authed bytes").to_vec();
        (status, bytes)
    }

    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let mcp_settings = data.path().join("desktop_settings.json");
    fs::write(
        &mcp_settings,
        r#"{"mcp":{"enabled":true,"full_control":true}}"#,
    )
    .expect("write mcp settings");
    let state = state.with_mcp_settings(&mcp_settings);

    seed_folder(&state, 1, None, "Public", None);
    seed_folder(&state, 2, None, "Vault", None);
    seed_folder(&state, 3, None, "Nested Vault", Some(FolderId(2)));
    let sha_hex: String = sha2::Sha256::digest(b"vault-pass")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    sql(
        &state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"{sha_hex}\",\"passwordTips\":\"Vault hint\"}}' WHERE id = 2;"
        ),
    );

    seed_item(
        &state,
        10,
        "PUB00001",
        "public-item",
        "png",
        &[],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        20,
        "VLT00001",
        "vault-item",
        "png",
        &[],
        &[FolderId(2)],
    );
    seed_item(
        &state,
        21,
        "VLT00002",
        "nested-item",
        "png",
        &[],
        &[FolderId(3)],
    );
    state.hydrate_index().expect("hydrate index");

    // Write 1x1 PNG originals + thumbnails for items 10 and 20 under `<data_dir>/uploads/`.
    let png_1x1 = {
        let mut buf = Vec::new();
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([20, 120, 220, 255]));
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .expect("encode png");
        buf
    };
    for (eid, name) in [("PUB00001", "public-item"), ("VLT00001", "vault-item")] {
        let dir = data.path().join("uploads").join(format!("{eid}.info"));
        fs::create_dir_all(&dir).expect("create info dir");
        fs::write(dir.join(format!("{name}.png")), &png_1x1).expect("write orig");
        fs::write(dir.join(format!("{name}_thumbnail.png")), &png_1x1).expect("write thumb");
    }

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. Delta sync excludes all locked & descendant items.
    let (status, delta) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{delta}");
    let synced_ids: Vec<&str> = delta["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert_eq!(synced_ids, vec!["PUB00001"]);

    // 2. Direct item info, comments, and media endpoints return uniform 404 for locked items to
    //    prevent a 403-vs-404 existence oracle.
    for path in [
        "/api/item/info?id=VLT00001",
        "/api/item/info?id=VLT00002",
        "/api/item/comments?id=VLT00001",
        "/api/item/thumbnail?id=VLT00001",
        "/api/item/original?id=VLT00001",
    ] {
        let (st, _) = get_authed(addr, path, PHONE).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "expected uniform 404 on {path}");
    }

    let (st, recent) = get_authed_json(addr, "/api/folder/listRecent", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{recent}");
    let vault_recent = recent["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "Vault")
        .unwrap();
    assert_eq!(vault_recent["isLocked"], true);
    assert_eq!(vault_recent["itemCount"], 0);

    // Attempt to strip locked folder via `/api/item/update`, `/api/item/batch-update`, and `/api/item/moveToTrash`.
    let (st, upd) = post_as(
        addr,
        "/api/item/update",
        PHONE,
        json!({ "id": "VLT00001", "folders": ["1"] }),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{upd}");

    let (st, bupd) = post_as(
        addr,
        "/api/item/batch-update",
        PHONE,
        json!({ "ids": ["VLT00001"], "update": { "folders": ["1"] } }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{bupd}");
    assert_eq!(bupd["data"]["results"][0]["status"], 403);

    let (st, tr) = post_as(
        addr,
        "/api/item/moveToTrash",
        PHONE,
        json!({ "itemIds": ["VLT00001"] }),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{tr}");

    // 3. MCP tools also hide locked folders/items, redact verifiers, and reject locked mutations.
    let mcp_folders = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_list_folders".into(),
            arguments: json!({}),
        },
    );
    assert!(mcp_folders.ok, "{mcp_folders:?}");
    let mcp_vault = mcp_folders.payload["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "Vault")
        .unwrap();
    assert_eq!(mcp_vault["item_count"], 0);
    assert!(mcp_vault["eagle_extra_json"].is_null());

    let mcp_search = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_query".into(),
            arguments: json!({}),
        },
    );
    assert!(mcp_search.ok, "{mcp_search:?}");
    assert_eq!(mcp_search.payload["total_count"], 1);

    let mcp_get = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_get_item".into(),
            arguments: json!({ "item_id": 20 }),
        },
    );
    assert!(!mcp_get.ok);
    assert_eq!(mcp_get.payload["error"], "not_found");

    let mcp_apply = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_apply_change_set".into(),
            arguments: json!({
                "summary": "Try stripping lock",
                "ops": [phoenix_core::ChangeOp::RemoveFromFolder {
                    item_id: ItemId(20),
                    folder_id: FolderId(2),
                }]
            }),
        },
    );
    assert!(!mcp_apply.ok);
    assert_eq!(mcp_apply.payload["error"], "forbidden");

    // 4. Raw SHA-256 hex digest is rejected as a plaintext password on `/api/folder/unlock`.
    let (st, raw_digest_try) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "3", "password": sha_hex }),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{raw_digest_try}");

    // 5. Real password unlocks the blocking ancestor for `PHONE` only (`LOCAL` stays locked),
    // updates `/api/folder/list` ETag, allows live read/media on `PHONE`, while keeping `/api/sync/delta`
    // and MCP strictly locked.
    let (st, unlocked_reply) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "3", "password": "vault-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{unlocked_reply}");
    assert_eq!(unlocked_reply["data"]["isLocked"], false);

    let (st, phone_info) = get_authed_json(addr, "/api/item/info?id=VLT00001", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{phone_info}");
    let (st, _) = get_authed(addr, "/api/item/thumbnail?id=VLT00001", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = get_authed(addr, "/api/item/original?id=VLT00001", PHONE).await;
    assert_eq!(st, StatusCode::OK);

    // Another token (`LOCAL`) does not share `PHONE`'s unlocked session.
    let (st, _) = get_authed(addr, "/api/item/info?id=VLT00001", LOCAL).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Delta sync still excludes password-protected items even while unlocked in `PHONE`'s session!
    let (st, delta_after_unlock) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        delta_after_unlock["data"]["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 6. Relocking immediately blocks `PHONE` again.
    let (st, locked_reply) = post_as(addr, "/api/folder/lock", PHONE, json!({ "id": "2" })).await;
    assert_eq!(st, StatusCode::OK, "{locked_reply}");
    assert_eq!(locked_reply["data"]["isLocked"], true);
    let (st, _) = get_authed(addr, "/api/item/info?id=VLT00001", PHONE).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn folder_list_recent_and_tag_groups_run_without_n_plus_one_queries() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let data = tempfile::tempdir().unwrap();
    let state = DaemonState::open(&data.path().join("phoenix.db")).unwrap();
    {
        let db = state.lock_db().unwrap();
        let conn = db.conn();
        // Seed 25 folders (parent + children + colors + items) and 15 tag groups with 3 tags each.
        conn.execute(
            "INSERT INTO folders (id, eagle_id, parent_id, name, modified_at_ms, sort_order, pinned)
             VALUES (1, 'F_ROOT', NULL, 'Root', 1000, 0, 0)",
            [],
        )
        .unwrap();
        let mut colors = std::collections::BTreeMap::new();
        for f in 2..=25u32 {
            let parent = if f % 2 == 0 { Some(1u32) } else { Some(f - 1) };
            conn.execute(
                "INSERT INTO folders (id, eagle_id, parent_id, name, modified_at_ms, sort_order, pinned)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?1, 0)",
                rusqlite::params![f, format!("F_{f:02}"), parent, format!("Folder {f}"), i64::from(f) * 1000],
            )
            .unwrap();
            colors.insert(f.to_string(), "#FF0000".to_string());
        }
        phoenix_db::manage::write_folder_colors(conn, &colors).unwrap();
        conn.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
             VALUES (1, 'I1', 'a', 'png', 'image', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 25, 0), (1, 24, 0)",
            [],
        )
        .unwrap();

        for g in 1..=15i64 {
            conn.execute(
                "INSERT INTO tag_groups (id, name, color_hex, collapsed_by_default)
                 VALUES (?1, ?2, '#8e8e93', 0)",
                rusqlite::params![g, format!("Group {g:02}")],
            )
            .unwrap();
            for k in 1..=3i64 {
                conn.execute(
                    "INSERT INTO tags (name, group_id) VALUES (?1, ?2)",
                    rusqlite::params![format!("g{g:02}_tag_{k}"), g],
                )
                .unwrap();
            }
        }
        conn.execute(
            "INSERT INTO tags (name, group_id) VALUES ('ungrouped_only', NULL)",
            [],
        )
        .unwrap();
    }
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Instrument the writer and all pooled readers to count SELECT preparations.
    let selects = Arc::new(AtomicUsize::new(0));
    {
        let mut writer = state.lock_db().unwrap();
        let sc = Arc::clone(&selects);
        writer
            .conn_mut()
            .authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                if matches!(ctx.action, rusqlite::hooks::AuthAction::Select) {
                    sc.fetch_add(1, Ordering::SeqCst);
                }
                rusqlite::hooks::Authorization::Allow
            }))
            .unwrap();
        let mut readers: Vec<_> = (0..state.reader_count())
            .map(|_| state.read_db().unwrap())
            .collect();
        for reader in &mut readers {
            let sc = Arc::clone(&selects);
            reader
                .conn_mut()
                .authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                    if matches!(ctx.action, rusqlite::hooks::AuthAction::Select) {
                        sc.fetch_add(1, Ordering::SeqCst);
                    }
                    rusqlite::hooks::Authorization::Allow
                }))
                .unwrap();
        }
    }

    selects.store(0, Ordering::SeqCst);
    let (st, recent) = get_authed_json(addr, "/api/folder/listRecent", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{recent}");
    let recent_selects = selects.load(Ordering::SeqCst);
    let list = recent["data"].as_array().unwrap();
    assert_eq!(list.len(), 20);
    assert_eq!(list[0]["id"], "F_25");
    assert_eq!(list[0]["parent"], "F_24");
    assert_eq!(list[0]["itemCount"], 1);
    assert_eq!(list[0]["color"], "#FF0000");
    assert_eq!(list[1]["id"], "F_24");
    assert_eq!(list[1]["children"], json!(["F_25"]));
    assert!(
        recent_selects <= 12,
        "GET /api/folder/listRecent should run constant queries for 20 folders, got {recent_selects}"
    );

    selects.store(0, Ordering::SeqCst);
    let (st, groups) = get_authed_json(addr, "/api/tag/groups", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{groups}");
    let group_selects = selects.load(Ordering::SeqCst);
    let groups_arr = groups["data"].as_array().unwrap();
    assert_eq!(groups_arr.len(), 15);
    assert_eq!(groups_arr[0]["name"], "Group 01");
    assert_eq!(
        groups_arr[0]["tags"],
        json!(["g01_tag_1", "g01_tag_2", "g01_tag_3"])
    );
    assert!(
        group_selects <= 4,
        "GET /api/tag/groups should run constant queries for 15 groups, got {group_selects}"
    );

    // Cascade delete of a multi-level subtree removes the root and every descendant.
    let (st, deleted) = post_as(
        addr,
        "/api/folder/delete",
        LOCAL,
        json!({ "folderId": "F_ROOT", "mode": "cascade" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["data"]["removed"].as_array().unwrap().len(), 25);
    assert_eq!(deleted["data"]["itemsFiledOut"], 2);
}

async fn get_bytes_as(
    addr: std::net::SocketAddr,
    path: &str,
    token: &str,
) -> (StatusCode, Vec<u8>) {
    let resp = reqwest::Client::new()
        .get(rpc_url(addr, path))
        .bearer_auth(token)
        .send()
        .await
        .expect("get authed");
    let status = resp.status();
    let bytes = resp.bytes().await.expect("bytes").to_vec();
    (status, bytes)
}

#[tokio::test]
async fn set_thumbnail_updates_custom_cover_respects_trust_read_only_and_locks() {
    use base64::Engine as _;
    use image::{ExtendedColorType, ImageEncoder};
    use sha2::Digest as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let lib_dir = dir.path().join("adopted.library");
    let eagle_info = lib_dir.join("images").join("ZIP00000001.info");
    fs::create_dir_all(&eagle_info).expect("eagle info");
    fs::write(eagle_info.join("bundle.zip"), b"PK\x03\x04zip-bytes").expect("zip");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open daemon state")
        .with_data_dir(dir.path().to_path_buf())
        .with_mcp_settings(settings_file(dir.path(), r#"{ "read_only_mode": false }"#));
    sql(
        &state,
        &format!(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', '{}')",
            lib_dir.to_string_lossy().replace('\'', "''")
        ),
    );
    seed_item(&state, 1, "ZIP00000001", "bundle", "zip", &[], &[]);
    sql(
        &state,
        "UPDATE items SET kind = 'other', width = 0, height = 0, modified_at_ms = 1000 WHERE id = 1",
    );

    // Locked folder item (id 2).
    seed_folder(&state, 9, Some("LOCKF9"), "Vault", None);
    let sha_hex: String = sha2::Sha256::digest(b"secret-lock")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    sql(
        &state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"{sha_hex}\"}}' WHERE id = 9"
        ),
    );
    seed_item(
        &state,
        2,
        "LOCKED00001",
        "secret",
        "jpg",
        &[],
        &[FolderId(9)],
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Encode a 12x8 solid RGB PNG as base64.
    let mut png = Vec::new();
    let rgba = [30u8, 160, 240, 255].repeat(12 * 8);
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&rgba, 12, 8, ExtendedColorType::Rgba8)
        .expect("encode png");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);

    // 1. Paired phone is forbidden (403); unauthenticated is 401.
    let resp = reqwest::Client::new()
        .post(rpc_url(addr, "/api/item/setThumbnail"))
        .json(&json!({ "id": "ZIP00000001", "dataBase64": b64 }))
        .send()
        .await
        .expect("post unauth");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let (st, phone_reply) = post_as(
        addr,
        "/api/item/setThumbnail",
        PHONE,
        json!({ "id": "ZIP00000001", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{phone_reply}");

    // 2. Read-Only Mode refuses with 423.
    settings_file(dir.path(), r#"{ "read_only_mode": true }"#);
    let (st, ro_reply) = post_as(
        addr,
        "/api/item/setThumbnail",
        LOCAL,
        json!({ "id": "ZIP00000001", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::LOCKED, "{ro_reply}");
    settings_file(dir.path(), r#"{ "read_only_mode": false }"#);

    // 3. Locked folder item is refused with uniform 404 (no 403-vs-404 existence oracle).
    let (st, lock_reply) = post_as(
        addr,
        "/api/item/setThumbnail",
        LOCAL,
        json!({ "id": "LOCKED00001", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{lock_reply}");

    // 4. Invalid image payload answers 422.
    let bad_b64 = base64::engine::general_purpose::STANDARD.encode(b"not-an-image");
    let (st, bad_reply) = post_as(
        addr,
        "/api/item/setThumbnail",
        LOCAL,
        json!({ "id": "ZIP00000001", "dataBase64": bad_b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad_reply}");

    // 5. Trusted local caller sets custom thumbnail on the non-previewable adopted item.
    let (st, ok_reply) = post_as(
        addr,
        "/api/item/setThumbnail",
        LOCAL,
        json!({ "id": "ZIP00000001", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ok_reply}");
    assert_eq!(ok_reply["data"]["thumbnailRewritten"], true);
    assert!(
        !ok_reply["data"]["palettes"].as_array().unwrap().is_empty(),
        "palettes updated"
    );
    assert!(ok_reply["data"]["modifiedAtMs"].as_i64().unwrap() > 1000);
    // Adopted Eagle library stays completely untouched.
    assert!(!eagle_info.join("bundle_thumbnail.webp").exists());
    assert!(!eagle_info.join("bundle_thumbnail.jpg").exists());

    // Both `GET /api/item/thumbnail` (from uploads) and `GET /api/item/original` (from Eagle) work!
    let (st, thumb_bytes) = get_bytes_as(addr, "/api/item/thumbnail?id=ZIP00000001", LOCAL).await;
    assert_eq!(st, StatusCode::OK);
    assert!(image::load_from_memory(&thumb_bytes).is_ok());

    let (st, orig_bytes) = get_bytes_as(addr, "/api/item/original?id=ZIP00000001", LOCAL).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(orig_bytes.as_slice(), b"PK\x03\x04zip-bytes");
}

#[tokio::test]
async fn psd_upload_and_on_the_fly_thumbnail_decode_pure_rust() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lib_dir = dir.path().join("adopted.library");
    let psd_info = lib_dir.join("images").join("PSDITEM0001.info");
    fs::create_dir_all(&psd_info).expect("psd info");

    // Minimal valid 4x2 raw RGB8 PSD v1 file (pure red top row, pure blue bottom row).
    let mut psd = Vec::new();
    psd.extend_from_slice(b"8BPS");
    psd.extend_from_slice(&1u16.to_be_bytes());
    psd.extend_from_slice(&[0u8; 6]);
    psd.extend_from_slice(&3u16.to_be_bytes()); // RGB
    psd.extend_from_slice(&2u32.to_be_bytes()); // height
    psd.extend_from_slice(&4u32.to_be_bytes()); // width
    psd.extend_from_slice(&8u16.to_be_bytes()); // depth
    psd.extend_from_slice(&3u16.to_be_bytes()); // RGB color mode
    psd.extend_from_slice(&0u32.to_be_bytes()); // color mode data len
    psd.extend_from_slice(&0u32.to_be_bytes()); // image resources len
    psd.extend_from_slice(&0u32.to_be_bytes()); // layer/mask len
    psd.extend_from_slice(&0u16.to_be_bytes()); // raw compression
    psd.extend_from_slice(&[255, 255, 255, 255, 0, 0, 0, 0]); // R
    psd.extend_from_slice(&[0; 8]); // G
    psd.extend_from_slice(&[0, 0, 0, 0, 255, 255, 255, 255]); // B

    fs::write(psd_info.join("artwork.psd"), &psd).expect("write psd");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    sql(
        &state,
        &format!(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', '{}')",
            lib_dir.to_string_lossy().replace('\'', "''")
        ),
    );
    seed_item(&state, 1, "PSDITEM0001", "artwork", "psd", &[], &[]);
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. Adopted opaque PSD without sidecar renders a compact JPEG preview on `/api/item/thumbnail`
    //    with versioned ETag and private Cache-Control.
    let client = reqwest::Client::new();
    let resp = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=PSDITEM0001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("get psd thumb");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_text(&resp, "content-type"), "image/jpeg");
    assert_eq!(header_text(&resp, "cache-control"), "private, max-age=3600");
    let etag = header_text(&resp, "etag");
    assert!(
        etag.contains("-psd-thumb-v2-1536"),
        "unexpected versioned psd etag: {etag}"
    );
    let thumb_bytes = resp.bytes().await.expect("psd jpeg bytes").to_vec();
    assert!(thumb_bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
    let decoded = image::load_from_memory(&thumb_bytes).expect("valid rendered psd jpeg");
    assert_eq!((decoded.width(), decoded.height()), (4, 2));

    // Conditional revalidation with the PSD v2 ETag answers 304 Not Modified cleanly.
    let not_mod = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=PSDITEM0001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .expect("conditional psd thumb");
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(header_text(&not_mod, "etag"), etag);
    assert!(not_mod.bytes().await.expect("empty 304").is_empty());

    // 2. Refreshing palette on the PSD extracts palette, dimensions, and pHash cleanly.
    let (st, refresh_reply) = post_as(
        addr,
        "/api/item/refreshPalette",
        LOCAL,
        json!({ "id": "PSDITEM0001" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{refresh_reply}");
    assert_eq!(refresh_reply["data"]["width"], 4);
    assert_eq!(refresh_reply["data"]["height"], 2);
    assert!(
        !refresh_reply["data"]["palettes"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 3. Second thumbnail request hits the in-memory `psd_thumb_cache` even if all render
    //    permits are currently held.
    let permits: Vec<_> = (0..crate::state::PSD_RENDER_PERMITS)
        .map(|_| state.psd_render.clone().try_acquire_owned().unwrap())
        .collect();
    let (st, cached_bytes) = get_bytes_as(addr, "/api/item/thumbnail?id=PSDITEM0001", LOCAL).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cached_bytes, thumb_bytes);

    // 4. Clearing memory cache (simulating daemon restart) still hits `<data_dir>/render_cache/`
    //    without acquiring any PSD render permits.
    state
        .psd_thumb_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    let (st, disk_bytes) = get_bytes_as(addr, "/api/item/thumbnail?id=PSDITEM0001", LOCAL).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(disk_bytes, thumb_bytes);
    drop(permits);

    // 5. Transparent RGBA PSD (negative merged layer count) renders lossless WebP preserving alpha!
    let alpha_info = lib_dir.join("images").join("PSDALPHA001.info");
    fs::create_dir_all(&alpha_info).expect("alpha psd info");
    let mut alpha_psd = Vec::new();
    alpha_psd.extend_from_slice(b"8BPS");
    alpha_psd.extend_from_slice(&1u16.to_be_bytes());
    alpha_psd.extend_from_slice(&[0u8; 6]);
    alpha_psd.extend_from_slice(&4u16.to_be_bytes()); // RGBA
    alpha_psd.extend_from_slice(&2u32.to_be_bytes()); // height
    alpha_psd.extend_from_slice(&2u32.to_be_bytes()); // width
    alpha_psd.extend_from_slice(&8u16.to_be_bytes()); // depth
    alpha_psd.extend_from_slice(&3u16.to_be_bytes()); // RGB color mode
    alpha_psd.extend_from_slice(&0u32.to_be_bytes()); // color mode data len
    alpha_psd.extend_from_slice(&0u32.to_be_bytes()); // image resources len
    alpha_psd.extend_from_slice(&6u32.to_be_bytes()); // layer/mask len
    alpha_psd.extend_from_slice(&2u32.to_be_bytes()); // layer info len
    alpha_psd.extend_from_slice(&(-1i16).to_be_bytes()); // negative layer count -> merged alpha
    alpha_psd.extend_from_slice(&0u16.to_be_bytes()); // raw compression
    alpha_psd.extend_from_slice(&[255, 0, 0, 255]); // R
    alpha_psd.extend_from_slice(&[0, 255, 0, 255]); // G
    alpha_psd.extend_from_slice(&[0, 0, 255, 255]); // B
    alpha_psd.extend_from_slice(&[255, 255, 255, 120]); // A (semi-transparent bottom-right)
    fs::write(alpha_info.join("sprite.psd"), &alpha_psd).expect("write alpha psd");
    seed_item(&state, 2, "PSDALPHA001", "sprite", "psd", &[], &[]);

    let resp = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=PSDALPHA001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("get alpha psd thumb");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_text(&resp, "content-type"), "image/webp");
    let webp_bytes = resp.bytes().await.expect("psd webp bytes");
    assert_eq!(&webp_bytes[0..4], b"RIFF");
    assert_eq!(&webp_bytes[8..12], b"WEBP");
    let rgba = image::load_from_memory(&webp_bytes)
        .expect("decode alpha psd webp")
        .to_rgba8();
    assert_eq!(rgba.get_pixel(1, 1).0, [255, 255, 255, 120]);
}

#[tokio::test]
async fn protected_svg_psd_and_pdf_renders_never_touch_disk_or_shared_cache_and_send_no_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());

    // Create a password-protected folder (id = 2) and an unpassworded child subfolder (id = 3)
    // inheriting protection from its locked ancestor.
    sql(
        &state,
        "INSERT INTO folders (id, eagle_id, name, eagle_extra_json) \
         VALUES (2, 'LOCKED0001', 'Vault', '{\"password\":\"vault-secret\"}');",
    );
    sql(
        &state,
        "INSERT INTO folders (id, parent_id, eagle_id, name) \
         VALUES (3, 2, 'LOCKEDCHILD1', 'Vault Child');",
    );

    let uploads = dir.path().join("uploads");
    // 1. Protected SVG
    let svg_info = uploads.join("SECSVG00001.info");
    fs::create_dir_all(&svg_info).expect("svg info");
    let xmlns = concat!("http", ":", "//", "www.w3.org/2000/svg");
    fs::write(
        svg_info.join("secret.svg"),
        format!(
            "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"32\">\
               <rect width=\"32\" height=\"32\" fill=\"rgb(200,50,50)\"/>\
             </svg>"
        ),
    )
    .expect("write secret svg");
    seed_item(
        &state,
        10,
        "SECSVG00001",
        "secret",
        "svg",
        &[],
        &[FolderId(2)],
    );

    // 2. Protected PSD
    let psd_info = uploads.join("SECPSD00001.info");
    fs::create_dir_all(&psd_info).expect("psd info");
    let mut psd = Vec::new();
    psd.extend_from_slice(b"8BPS");
    psd.extend_from_slice(&1u16.to_be_bytes());
    psd.extend_from_slice(&[0u8; 6]);
    psd.extend_from_slice(&3u16.to_be_bytes());
    psd.extend_from_slice(&2u32.to_be_bytes());
    psd.extend_from_slice(&2u32.to_be_bytes());
    psd.extend_from_slice(&8u16.to_be_bytes());
    psd.extend_from_slice(&3u16.to_be_bytes());
    psd.extend_from_slice(&0u32.to_be_bytes());
    psd.extend_from_slice(&0u32.to_be_bytes());
    psd.extend_from_slice(&0u32.to_be_bytes());
    psd.extend_from_slice(&0u16.to_be_bytes());
    psd.extend_from_slice(&[200, 200, 200, 200, 50, 50, 50, 50, 10, 10, 10, 10]);
    fs::write(psd_info.join("secret.psd"), &psd).expect("write secret psd");
    seed_item(
        &state,
        11,
        "SECPSD00001",
        "secret",
        "psd",
        &[],
        &[FolderId(2)],
    );

    // 3. Protected PDF
    let pdf_info = uploads.join("SECPDF00001.info");
    fs::create_dir_all(&pdf_info).expect("pdf info");
    let pdf_bytes = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
        2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
        3 0 obj << /Type /Page /Parent 2 0 R >> endobj\n%%EOF\n";
    fs::write(pdf_info.join("secret.pdf"), pdf_bytes).expect("write secret pdf");
    seed_item(
        &state,
        12,
        "SECPDF00001",
        "secret",
        "pdf",
        &[],
        &[FolderId(2)],
    );

    // 4. Descendant-folder PSD (in child folder 3 under locked ancestor 2)
    let child_psd_info = uploads.join("SECCHILDPSD1.info");
    fs::create_dir_all(&child_psd_info).expect("child psd info");
    fs::write(child_psd_info.join("nested.psd"), &psd).expect("write nested psd");
    seed_item(
        &state,
        13,
        "SECCHILDPSD1",
        "nested",
        "psd",
        &[],
        &[FolderId(3)],
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let client = reqwest::Client::new();

    // While locked, all protected endpoints (including descendant folder items) return uniform 404.
    for path in [
        "/api/item/thumbnail?id=SECSVG00001",
        "/api/item/thumbnail?id=SECPSD00001",
        "/api/item/thumbnail?id=SECCHILDPSD1",
        "/api/item/pdf-info?id=SECPDF00001",
    ] {
        let resp = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("locked get");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
    }

    // Unlock folder 2 for LOCAL session.
    let (st, unlock_reply) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "2", "password": "vault-secret" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{unlock_reply}");

    // Unlocked protected SVG, PSD, descendant PSD, and PDF-info all succeed with `no-store`.
    let svg_resp = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=SECSVG00001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("unlocked svg");
    assert_eq!(svg_resp.status(), StatusCode::OK);
    assert_eq!(header_text(&svg_resp, "content-type"), "image/webp");
    assert_eq!(header_text(&svg_resp, "cache-control"), "no-store");

    let psd_resp = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=SECPSD00001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("unlocked psd");
    assert_eq!(psd_resp.status(), StatusCode::OK);
    assert_eq!(header_text(&psd_resp, "content-type"), "image/jpeg");
    assert_eq!(header_text(&psd_resp, "cache-control"), "no-store");

    let child_psd_resp = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=SECCHILDPSD1"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("unlocked descendant psd");
    assert_eq!(child_psd_resp.status(), StatusCode::OK);
    assert_eq!(header_text(&child_psd_resp, "content-type"), "image/jpeg");
    assert_eq!(header_text(&child_psd_resp, "cache-control"), "no-store");

    let pdf_resp = client
        .get(rpc_url(addr, "/api/item/pdf-info?id=SECPDF00001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("unlocked pdf-info");
    assert_eq!(pdf_resp.status(), StatusCode::OK);
    assert_eq!(header_text(&pdf_resp, "cache-control"), "no-store");

    // CRITICAL PRIVACY INVARIANT: ZERO entries in shared in-memory caches AND ZERO files in
    // `<data_dir>/render_cache/`!
    assert_eq!(state.svg_thumb_cache.lock().unwrap().len(), 0);
    assert_eq!(state.psd_thumb_cache.lock().unwrap().len(), 0);
    assert_eq!(state.pdf_info_cache.lock().unwrap().len(), 0);
    assert_eq!(state.pdf_page_cache.lock().unwrap().len(), 0);
    assert!(
        !dir.path().join("render_cache").exists(),
        "protected renders must never create or write to <data_dir>/render_cache/"
    );

    // Re-locking immediately blocks again with uniform 404.
    let (st, _) = post_as(addr, "/api/folder/lock", LOCAL, json!({ "id": "2" })).await;
    assert_eq!(st, StatusCode::OK);
    let relocked = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=SECSVG00001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("relocked svg");
    assert_eq!(relocked.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn set_thumbnail_never_deletes_original_named_thumbnail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let uploads_info = dir.path().join("uploads").join("THMBORIG001.info");
    fs::create_dir_all(&uploads_info).expect("uploads info");

    // Original file itself is legitimately named `foo_thumbnail.png`.
    let orig_img = image::RgbaImage::from_pixel(6, 6, image::Rgba([20, 120, 220, 255]));
    let orig_path = uploads_info.join("foo_thumbnail.png");
    orig_img.save(&orig_path).expect("save original");
    let orig_bytes = fs::read(&orig_path).expect("read orig");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    seed_item(&state, 1, "THMBORIG001", "foo_thumbnail", "png", &[], &[]);
    let addr = spawn_router(lan_router(state, None)).await;

    let mut cover_png = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(8, 8, image::Rgb([240, 40, 20])))
        .write_to(
            &mut std::io::Cursor::new(&mut cover_png),
            image::ImageFormat::Png,
        )
        .expect("encode cover");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&cover_png);

    let (st, reply) = post_as(
        addr,
        "/api/item/setThumbnail",
        LOCAL,
        json!({ "id": "THMBORIG001", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert!(
        orig_path.is_file(),
        "original foo_thumbnail.png must never be deleted"
    );
    assert_eq!(fs::read(&orig_path).expect("re-read orig"), orig_bytes);
    let written = reply["data"]["thumbnailPath"].as_str().unwrap();
    assert!(
        written.ends_with("THMBORIG001_thumbnail.jpg"),
        "fallback stem uses eagle_id: {written}"
    );

    // `GET /api/item/thumbnail` must serve the newly written red cover, NOT the blue original.
    let (st, served_thumb) = get_bytes_as(addr, "/api/item/thumbnail?id=THMBORIG001", LOCAL).await;
    assert_eq!(st, StatusCode::OK);
    let served_rgb = image::load_from_memory(&served_thumb)
        .expect("decode served thumbnail")
        .to_rgb8();
    let px = served_rgb.get_pixel(0, 0).0;
    assert!(
        px[0] > 180 && px[2] < 80,
        "expected red custom thumbnail, got RGB {px:?}"
    );

    // `GET /api/item/original` still serves the untouched blue original bytes.
    let (st, served_orig) = get_bytes_as(addr, "/api/item/original?id=THMBORIG001", LOCAL).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(served_orig, orig_bytes);

    // `POST /api/item/resetThumbnail` regenerates the blue default thumbnail from `foo_thumbnail.png`
    // without ever deleting or modifying `foo_thumbnail.png`.
    let (st, reset_reply) = post_as(
        addr,
        "/api/item/resetThumbnail",
        LOCAL,
        json!({ "id": "THMBORIG001" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reset_reply}");
    assert_eq!(reset_reply["data"]["thumbnailRegenerated"], true);
    assert!(
        orig_path.is_file(),
        "original foo_thumbnail.png must still exist after resetThumbnail"
    );
    assert_eq!(fs::read(&orig_path).expect("re-read orig"), orig_bytes);

    let (st, reset_thumb) = get_bytes_as(addr, "/api/item/thumbnail?id=THMBORIG001", LOCAL).await;
    assert_eq!(st, StatusCode::OK);
    let reset_rgb = image::load_from_memory(&reset_thumb)
        .expect("decode reset thumbnail")
        .to_rgb8();
    let px = reset_rgb.get_pixel(0, 0).0;
    assert!(
        px[2] > 180 && px[0] < 80,
        "expected regenerated blue thumbnail after reset, got RGB {px:?}"
    );
}

#[tokio::test]
async fn reset_thumbnail_restores_adopted_and_non_previewable_items_with_guards() {
    use base64::Engine as _;
    use image::{ExtendedColorType, ImageEncoder};
    use sha2::Digest as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let lib_dir = dir.path().join("adopted.library");

    // 1. Adopted non-previewable `.zip` item.
    let zip_eagle = lib_dir.join("images").join("ZIPRST00001.info");
    fs::create_dir_all(&zip_eagle).expect("zip eagle info");
    fs::write(zip_eagle.join("bundle.zip"), b"PK\x03\x04zip-bytes").expect("zip");

    // 2. Adopted Eagle image item with blue original + blue Eagle sidecar.
    let img_eagle = lib_dir.join("images").join("IMGRST00002.info");
    fs::create_dir_all(&img_eagle).expect("img eagle info");
    image::RgbImage::from_pixel(12, 12, image::Rgb([20, 60, 230]))
        .save(img_eagle.join("ocean.png"))
        .expect("save ocean.png");
    image::RgbImage::from_pixel(12, 12, image::Rgb([20, 60, 230]))
        .save(img_eagle.join("ocean_thumbnail.png"))
        .expect("save ocean_thumbnail.png");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open daemon state")
        .with_data_dir(dir.path().to_path_buf())
        .with_mcp_settings(settings_file(dir.path(), r#"{ "read_only_mode": false }"#));
    sql(
        &state,
        &format!(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', '{}')",
            lib_dir.to_string_lossy().replace('\'', "''")
        ),
    );
    seed_item(&state, 1, "ZIPRST00001", "bundle", "zip", &[], &[]);
    sql(
        &state,
        "UPDATE items SET kind = 'other', width = 0, height = 0, modified_at_ms = 1000 WHERE id = 1",
    );
    seed_item(&state, 2, "IMGRST00002", "ocean", "png", &[], &[]);

    // 3. Locked folder item (id 3).
    seed_folder(&state, 9, Some("LOCKR9"), "Vault", None);
    let sha_hex: String = sha2::Sha256::digest(b"secret-lock")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    sql(
        &state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"{sha_hex}\"}}' WHERE id = 9"
        ),
    );
    seed_item(
        &state,
        3,
        "LOCKRST0003",
        "secret",
        "jpg",
        &[],
        &[FolderId(9)],
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Encode a bright red custom thumbnail PNG as base64.
    let mut red_png = Vec::new();
    let rgba = [240u8, 30, 30, 255].repeat(12 * 12);
    image::codecs::png::PngEncoder::new(&mut red_png)
        .write_image(&rgba, 12, 12, ExtendedColorType::Rgba8)
        .expect("encode png");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&red_png);

    // Set custom thumbnails on both items first.
    let (st, set_zip) = post_as(
        addr,
        "/api/item/setThumbnail",
        LOCAL,
        json!({ "id": "ZIPRST00001", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{set_zip}");
    let zip_set_mod = set_zip["data"]["modifiedAtMs"].as_i64().unwrap();

    let (st, set_img) = post_as(
        addr,
        "/api/item/setThumbnail",
        LOCAL,
        json!({ "id": "IMGRST00002", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{set_img}");

    // Auth / Read-Only / Lock guards on resetThumbnail (both desktop and paired mobile).
    let resp = reqwest::Client::new()
        .post(rpc_url(addr, "/api/item/resetThumbnail"))
        .json(&json!({ "id": "ZIPRST00001" }))
        .send()
        .await
        .expect("post unauth");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    settings_file(dir.path(), r#"{ "read_only_mode": true }"#);
    let (st, ro_reply) = post_as(
        addr,
        "/api/item/resetThumbnail",
        LOCAL,
        json!({ "id": "ZIPRST00001" }),
    )
    .await;
    assert_eq!(st, StatusCode::LOCKED, "{ro_reply}");
    let (st, phone_ro_reply) = post_as(
        addr,
        "/api/item/resetThumbnail",
        PHONE,
        json!({ "id": "ZIPRST00001" }),
    )
    .await;
    assert_eq!(st, StatusCode::LOCKED, "{phone_ro_reply}");
    settings_file(dir.path(), r#"{ "read_only_mode": false }"#);

    // Browser extension Origin is rejected with 403 even with a valid bearer token.
    let ext_resp = reqwest::Client::new()
        .post(rpc_url(addr, "/api/item/resetThumbnail"))
        .header("Authorization", format!("Bearer {LOCAL}"))
        .header(
            "Origin",
            "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .json(&json!({ "id": "ZIPRST00001" }))
        .send()
        .await
        .expect("post extension origin");
    assert_eq!(ext_resp.status(), StatusCode::FORBIDDEN);

    let (st, lock_reply) = post_as(
        addr,
        "/api/item/resetThumbnail",
        LOCAL,
        json!({ "id": "LOCKRST0003" }),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{lock_reply}");
    let (st, phone_lock_reply) = post_as(
        addr,
        "/api/item/resetThumbnail",
        PHONE,
        json!({ "id": "LOCKRST0003" }),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{phone_lock_reply}");

    // Resetting the non-previewable `.zip` item removes the uploads override, clears palettes
    // and pHash, strictly bumps modifiedAtMs, and leaves the adopted Eagle original intact.
    let (st, reset_zip) = post_as(
        addr,
        "/api/item/resetThumbnail",
        LOCAL,
        json!({ "id": "ZIPRST00001" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reset_zip}");
    assert_eq!(reset_zip["data"]["customThumbnailRemoved"], true);
    assert_eq!(reset_zip["data"]["thumbnailRegenerated"], false);
    assert!(reset_zip["data"]["thumbnailPath"].is_null());
    assert!(reset_zip["data"]["palettes"].as_array().unwrap().is_empty());
    assert!(reset_zip["data"]["modifiedAtMs"].as_i64().unwrap() > zip_set_mod);
    assert!(
        !dir.path().join("uploads").join("ZIPRST00001.info").exists(),
        "empty uploads/<id>.info pruned after reset"
    );
    let (st, _) = get_bytes_as(addr, "/api/item/thumbnail?id=ZIPRST00001", LOCAL).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, zip_orig) = get_bytes_as(addr, "/api/item/original?id=ZIPRST00001", LOCAL).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(zip_orig.as_slice(), b"PK\x03\x04zip-bytes");

    // Resetting the adopted Eagle image as a paired mobile caller removes the red override from
    // `uploads/`, leaves Eagle untouched, bumps modifiedAtMs, and serves the original blue Eagle
    // thumbnail + restored blue palette again.
    let img_set_mod = set_img["data"]["modifiedAtMs"].as_i64().unwrap();
    let (st, reset_img) = post_as(
        addr,
        "/api/item/resetThumbnail",
        PHONE,
        json!({ "id": "IMGRST00002" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reset_img}");
    assert_eq!(reset_img["data"]["id"], "IMGRST00002");
    assert_eq!(reset_img["data"]["customThumbnailRemoved"], true);
    assert!(
        reset_img["data"]["modifiedAtMs"].as_i64().unwrap() > img_set_mod,
        "paired mobile resetThumbnail must advance modifiedAtMs"
    );
    assert!(
        !dir.path().join("uploads").join("IMGRST00002.info").exists(),
        "adopted item override dir removed"
    );
    assert!(img_eagle.join("ocean_thumbnail.png").is_file());
    let (st, served) = get_bytes_as(addr, "/api/item/thumbnail?id=IMGRST00002", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    let px = image::load_from_memory(&served)
        .expect("decode restored eagle thumb")
        .to_rgb8()
        .get_pixel(0, 0)
        .0;
    assert!(
        px[2] > 180 && px[0] < 80,
        "expected restored blue Eagle thumbnail, got RGB {px:?}"
    );

    // A Suzaku-owned image whose original cannot be decoded answers 422 without deleting
    // its existing custom thumbnail sidecar.
    let bad_dir = dir.path().join("uploads").join("BADIMG00004.info");
    fs::create_dir_all(&bad_dir).expect("bad img dir");
    fs::write(bad_dir.join("broken.png"), b"not-a-valid-png").expect("broken png");
    seed_item(&state, 4, "BADIMG00004", "broken", "png", &[], &[]);
    let (st, set_bad) = post_as(
        addr,
        "/api/item/setThumbnail",
        LOCAL,
        json!({ "id": "BADIMG00004", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{set_bad}");
    let bad_thumb_path =
        std::path::PathBuf::from(set_bad["data"]["thumbnailPath"].as_str().unwrap());
    assert!(bad_thumb_path.is_file());

    let (st, reset_bad) = post_as(
        addr,
        "/api/item/resetThumbnail",
        LOCAL,
        json!({ "id": "BADIMG00004" }),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{reset_bad}");
    assert!(
        bad_thumb_path.is_file(),
        "existing custom thumbnail must not be deleted when original image cannot decode"
    );
}

#[tokio::test]
async fn reset_thumbnail_paired_mobile_restores_owned_thumbnail_and_video_cover() {
    use base64::Engine as _;
    use image::{ExtendedColorType, ImageEncoder};
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open daemon state")
        .with_data_dir(dir.path().to_path_buf())
        .with_mcp_settings(settings_file(dir.path(), r#"{ "read_only_mode": false }"#));

    // 1. Suzaku-owned image item: green original in uploads/<id>.info/
    let img_dir = dir.path().join("uploads").join("MOBRST00001.info");
    fs::create_dir_all(&img_dir).expect("img dir");
    image::RgbImage::from_pixel(16, 16, image::Rgb([30, 210, 60]))
        .save(img_dir.join("leaf.png"))
        .expect("save leaf.png");
    seed_item(&state, 1, "MOBRST00001", "leaf", "png", &[], &[]);

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Set a bright red custom thumbnail via local desktop first.
    let mut red_png = Vec::new();
    let rgba = [240u8, 30, 30, 255].repeat(16 * 16);
    image::codecs::png::PngEncoder::new(&mut red_png)
        .write_image(&rgba, 16, 16, ExtendedColorType::Rgba8)
        .expect("encode red png");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&red_png);

    let (st, set_reply) = post_as(
        addr,
        "/api/item/setThumbnail",
        LOCAL,
        json!({ "id": "MOBRST00001", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{set_reply}");
    let set_mod = set_reply["data"]["modifiedAtMs"].as_i64().unwrap();

    // Missing / unknown id validation for paired mobile caller.
    let (st, bad_req) = post_as(addr, "/api/item/resetThumbnail", PHONE, json!({})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{bad_req}");
    let (st, missing_req) = post_as(
        addr,
        "/api/item/resetThumbnail",
        PHONE,
        json!({ "id": "DOESNOTEXIST" }),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{missing_req}");

    // Paired mobile caller resets the custom thumbnail and regenerates the green default thumbnail.
    let (st, reset_reply) = post_as(
        addr,
        "/api/item/resetThumbnail",
        PHONE,
        json!({ "id": "MOBRST00001" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reset_reply}");
    assert_eq!(reset_reply["data"]["id"], "MOBRST00001");
    assert_eq!(reset_reply["data"]["customThumbnailRemoved"], true);
    assert_eq!(reset_reply["data"]["thumbnailRegenerated"], true);
    assert!(
        reset_reply["data"].get("thumbnailPath").is_none(),
        "paired mobile must not receive absolute host filesystem paths: {reset_reply}"
    );
    assert!(reset_reply["data"]["modifiedAtMs"].as_i64().unwrap() > set_mod);

    let (st, served) = get_bytes_as(addr, "/api/item/thumbnail?id=MOBRST00001", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    let px = image::load_from_memory(&served)
        .expect("decode regenerated thumb")
        .to_rgb8()
        .get_pixel(0, 0)
        .0;
    assert!(
        px[1] > 180 && px[0] < 80,
        "expected regenerated green thumbnail after mobile reset, got RGB {px:?}"
    );

    // 2. If ffmpeg is available, verify full mobile video cover replace -> restore round-trip.
    let vid_dir = dir.path().join("uploads").join("MOBVID00002.info");
    fs::create_dir_all(&vid_dir).expect("vid dir");
    let vid_path = vid_dir.join("clip.mp4");
    let ffmpeg_ok = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=160x120:r=10:d=1",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=160x120:r=10:d=2",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0[v]",
            "-map",
            "[v]",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&vid_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    if ffmpeg_ok {
        seed_item(&state, 2, "MOBVID00002", "clip", "mp4", &[], &[]);
        sql(
            &state,
            "UPDATE items SET kind = 'video', duration_ms = 3000 WHERE id = 2",
        );

        // Paired mobile replaces the video cover with a frame from the red tail via captureFrame.
        let (st, cap_reply) = post_as(
            addr,
            "/api/item/captureFrame",
            PHONE,
            json!({ "id": "MOBVID00002", "positionMs": 2200, "mode": "thumbnail" }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{cap_reply}");
        let cap_mod = cap_reply["data"]["modifiedAtMs"].as_i64().unwrap();

        let (st, cap_thumb) = get_bytes_as(addr, "/api/item/thumbnail?id=MOBVID00002", PHONE).await;
        assert_eq!(st, StatusCode::OK);
        let cap_px = image::load_from_memory(&cap_thumb)
            .expect("decode captured cover")
            .to_rgb8()
            .get_pixel(8, 8)
            .0;
        assert!(
            cap_px[0] > 180 && cap_px[2] < 80,
            "expected red captured video cover, got RGB {cap_px:?}"
        );

        // Paired mobile restores the original video cover via resetThumbnail.
        let (st, vid_reset) = post_as(
            addr,
            "/api/item/resetThumbnail",
            PHONE,
            json!({ "id": "MOBVID00002" }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{vid_reset}");
        assert_eq!(vid_reset["data"]["id"], "MOBVID00002");
        assert_eq!(vid_reset["data"]["customThumbnailRemoved"], true);
        assert_eq!(vid_reset["data"]["thumbnailRegenerated"], true);
        assert!(vid_reset["data"]["modifiedAtMs"].as_i64().unwrap() > cap_mod);

        let (st, restored_thumb) =
            get_bytes_as(addr, "/api/item/thumbnail?id=MOBVID00002", PHONE).await;
        assert_eq!(st, StatusCode::OK);
        let restored_px = image::load_from_memory(&restored_thumb)
            .expect("decode restored video cover")
            .to_rgb8()
            .get_pixel(8, 8)
            .0;
        assert!(
            restored_px[2] > 180 && restored_px[0] < 80,
            "expected restored blue default video cover, got RGB {restored_px:?}"
        );
    }
}

#[tokio::test]
async fn psd_refresh_preserves_true_header_dimensions_when_using_embedded_thumb() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lib_dir = dir.path().join("adopted.library");
    let psd_info = lib_dir.join("images").join("PSDBIG00001.info");
    fs::create_dir_all(&psd_info).expect("psd info");

    // Build a PSD whose header declares 4000x3000 with an embedded 16x12 JPEG thumbnail (resource 1036)
    // and no usable composite image, so decoding uses the 16x12 embedded thumbnail while true
    // header dimensions must remain 4000x3000.
    let mut jpeg = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        16,
        12,
        image::Rgb([30, 180, 90]),
    ))
    .write_to(
        &mut std::io::Cursor::new(&mut jpeg),
        image::ImageFormat::Jpeg,
    )
    .expect("encode jpeg");
    let mut res_data = Vec::new();
    res_data.extend_from_slice(&1u32.to_be_bytes()); // JPEG format
    res_data.extend_from_slice(&16u32.to_be_bytes());
    res_data.extend_from_slice(&12u32.to_be_bytes());
    res_data.extend_from_slice(&48u32.to_be_bytes());
    res_data.extend_from_slice(&576u32.to_be_bytes());
    res_data.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
    res_data.extend_from_slice(&24u16.to_be_bytes());
    res_data.extend_from_slice(&1u16.to_be_bytes());
    res_data.extend_from_slice(&jpeg);

    let mut resources = Vec::new();
    resources.extend_from_slice(b"8BIM");
    resources.extend_from_slice(&1036u16.to_be_bytes());
    resources.extend_from_slice(&[0, 0]);
    resources.extend_from_slice(&(res_data.len() as u32).to_be_bytes());
    resources.extend_from_slice(&res_data);
    if res_data.len() % 2 == 1 {
        resources.push(0);
    }

    let mut psd = Vec::new();
    psd.extend_from_slice(b"8BPS");
    psd.extend_from_slice(&1u16.to_be_bytes());
    psd.extend_from_slice(&[0u8; 6]);
    psd.extend_from_slice(&3u16.to_be_bytes());
    psd.extend_from_slice(&3000u32.to_be_bytes()); // height
    psd.extend_from_slice(&4000u32.to_be_bytes()); // width
    psd.extend_from_slice(&8u16.to_be_bytes());
    psd.extend_from_slice(&3u16.to_be_bytes());
    psd.extend_from_slice(&0u32.to_be_bytes()); // color mode data
    psd.extend_from_slice(&(resources.len() as u32).to_be_bytes());
    psd.extend_from_slice(&resources);
    psd.extend_from_slice(&0u32.to_be_bytes()); // layer/mask
    psd.extend_from_slice(&99u16.to_be_bytes()); // unsupported compression -> falls back to embedded thumb

    fs::write(psd_info.join("poster.psd"), &psd).expect("write big psd");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    sql(
        &state,
        &format!(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', '{}')",
            lib_dir.to_string_lossy().replace('\'', "''")
        ),
    );
    seed_item(&state, 1, "PSDBIG00001", "poster", "psd", &[], &[]);
    let addr = spawn_router(lan_router(state, None)).await;

    let (st, reply) = post_as(
        addr,
        "/api/item/refreshPalette",
        LOCAL,
        json!({ "id": "PSDBIG00001" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["width"], 4000);
    assert_eq!(reply["data"]["height"], 3000);
}

#[tokio::test]
async fn folder_unlock_rate_limits_429_and_bounds_argon2_concurrency() {
    use argon2::password_hash::{PasswordHasher as _, SaltString};

    let state = DaemonState::open_in_memory().expect("open state");
    assert_eq!(
        state.argon2_verify.available_permits(),
        crate::state::ARGON2_VERIFY_PERMITS
    );

    seed_folder(&state, 2, None, "Vault", None);
    let salt = SaltString::from_b64("c2FsdHlzYWx0eXNhbHQ").expect("salt");
    let params = argon2::Params::new(1024, 1, 1, None).expect("argon2 params");
    let phc = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password(b"argon-secret", &salt)
        .expect("hash password")
        .to_string();
    sql(
        &state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"{phc}\"}}' WHERE id = 2;"
        ),
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 5 failed attempts return 403; the 6th hits per-(session, folder) exponential backoff with 429 + Retry-After.
    for attempt in 0..5 {
        let (st, body) = post_as(
            addr,
            "/api/folder/unlock",
            PHONE,
            json!({ "id": "2", "password": format!("wrong-{attempt}") }),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "attempt {attempt}: {body}");
    }
    let resp = reqwest::Client::new()
        .post(rpc_url(addr, "/api/folder/unlock"))
        .header("Authorization", format!("Bearer {PHONE}"))
        .json(&json!({ "id": "2", "password": "argon-secret" }))
        .send()
        .await
        .expect("6th unlock request");
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        resp.headers().contains_key("retry-after"),
        "429 response must include Retry-After header"
    );

    // Another session (`LOCAL`) is not blocked by `PHONE`'s per-session backoff and succeeds with Argon2id.
    let (st, ok_body) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "2", "password": "argon-secret" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ok_body}");
    assert_eq!(ok_body["data"]["isLocked"], false);

    // Single in-flight verification per `(session, folder)`: while one Argon2id verification is
    // blocked waiting for permits, a concurrent request for the same `(session, folder)` gets 429
    // immediately instead of bypassing the 5-failure backoff.
    let held_permits = state
        .argon2_verify
        .clone()
        .acquire_many_owned(crate::state::ARGON2_VERIFY_PERMITS as u32)
        .await
        .expect("hold argon2 permits");
    let first_req = tokio::spawn(async move {
        post_as(
            addr,
            "/api/folder/unlock",
            LOCAL,
            json!({ "id": "2", "password": "argon-secret" }),
        )
        .await
    });
    let local_sid = DaemonState::session_id_for_token(LOCAL);
    for _ in 0..200 {
        let in_flight = state
            .unlock_limiter
            .lock()
            .expect("limiter")
            .is_in_flight(local_sid, FolderId(2));
        if in_flight {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let (second_status, second_body) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "2", "password": "wrong" }),
    )
    .await;
    assert_eq!(
        second_status,
        StatusCode::TOO_MANY_REQUESTS,
        "concurrent unlock for same (session, folder) must be throttled with 429: {second_body}"
    );
    drop(held_permits);
    let (first_st, first_body) = first_req.await.expect("first unlock join");
    assert_eq!(first_st, StatusCode::OK, "{first_body}");

    // Global attempts-per-minute cap runs BEFORE folder lookup (even unknown folder IDs get 429).
    state
        .unlock_limiter
        .lock()
        .expect("limiter")
        .set_global_max_per_min(1);
    let (st, capped) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "nonexistent-probe", "password": "argon-secret" }),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{capped}");
}

#[tokio::test]
async fn lock_cache_resists_uncommitted_tx_and_avoids_rescan_on_non_folder_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("phoenix.db");
    let state = DaemonState::open_lazy(&db_path).expect("open file-backed state");

    seed_folder(&state, 1, None, "Public", None);
    seed_folder(&state, 2, None, "Vault", None);
    seed_item(
        &state,
        10,
        "PUB00001",
        "public-item",
        "png",
        &[],
        &[FolderId(1)],
    );

    // Warm the lock cache (0 locked folders).
    {
        let db = state.read_db().expect("read_db");
        let snap = state.folder_lock_snapshot(&db).expect("initial snapshot");
        assert!(snap.all_protected_ids.is_empty());
    }
    let scans_after_warm = state.folder_lock_scan_count();
    assert!(scans_after_warm >= 1);

    // 1. Uncommitted rolled-back write transaction MUST NOT poison the shared cache.
    {
        let db = state.lock_db().expect("lock_db");
        let tx = rusqlite::Transaction::new_unchecked(
            db.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )
        .expect("begin immediate");
        tx.execute(
            "UPDATE folders SET eagle_extra_json = '{\"password\":\"temp\"}' WHERE id = 2",
            [],
        )
        .expect("uncommitted update");
        let in_tx_snap = state
            .folder_lock_snapshot(&db)
            .expect("in-tx local snapshot");
        assert_eq!(in_tx_snap.all_protected_ids, vec![FolderId(2)]);
        drop(tx); // rollback!
    }
    {
        let db = state.read_db().expect("read_db");
        let after_rollback = state.folder_lock_snapshot(&db).expect("after rollback");
        assert!(
            after_rollback.all_protected_ids.is_empty(),
            "rolled-back tx must never poison lock cache"
        );
    }

    // 2. Open read snapshot MUST NOT poison the shared cache with stale folder state.
    {
        let reader = state.read_db().expect("read_db");
        let _snap_tx = rusqlite::Transaction::new_unchecked(
            reader.conn(),
            rusqlite::TransactionBehavior::Deferred,
        )
        .expect("begin deferred");
        // Pin reader snapshot before external commit.
        let _: i64 = reader
            .conn()
            .query_row("SELECT COUNT(*) FROM folders", [], |r| r.get(0))
            .expect("pin snapshot");

        // External connection commits a password lock on folder 2.
        let ext = rusqlite::Connection::open(&db_path).expect("ext conn");
        ext.execute(
            "UPDATE folders SET eagle_extra_json = '{\"password\":\"ext-secret\"}' WHERE id = 2",
            [],
        )
        .expect("ext lock");
        drop(ext);

        // Calling folder_lock_snapshot on the stale read snapshot sees the old view locally...
        let stale = state.folder_lock_snapshot(&reader).expect("stale view");
        assert!(stale.all_protected_ids.is_empty());
        drop(_snap_tx);
        drop(reader);

        // ...but a fresh read sees the external lock (cache was NOT poisoned!).
        let fresh_reader = state.read_db().expect("fresh read_db");
        let fresh = state
            .folder_lock_snapshot(&fresh_reader)
            .expect("fresh snapshot");
        assert_eq!(fresh.all_protected_ids, vec![FolderId(2)]);
    }

    // 3. Non-folder writes (item rating update) advance the cache without re-scanning folders!
    let scans_before_item_write = state.folder_lock_scan_count();
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let (st, upd) = post_as(
        addr,
        "/api/item/update",
        PHONE,
        json!({ "id": "PUB00001", "star": 5 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{upd}");
    {
        let db = state.read_db().expect("read_db");
        let snap = state
            .folder_lock_snapshot(&db)
            .expect("after non-folder write");
        assert_eq!(snap.all_protected_ids, vec![FolderId(2)]);
    }
    assert_eq!(
        state.folder_lock_scan_count(),
        scans_before_item_write,
        "non-folder item update must not re-scan the folders table"
    );

    // 4. Folder write (`POST /api/folder/create`) invalidates folder_rev and re-scans folders.
    let (st, created) = post_as(
        addr,
        "/api/folder/create",
        LOCAL,
        json!({ "folderName": "New Folder" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    {
        let db = state.read_db().expect("read_db");
        let _ = state.folder_lock_snapshot(&db).expect("after folder write");
    }
    assert!(
        state.folder_lock_scan_count() > scans_before_item_write,
        "folder write must invalidate and re-scan folder locks"
    );
}

#[tokio::test]
async fn undo_paths_enforce_folder_locks_for_mcp_http_and_batches() {
    use crate::mcp::dispatch_mcp_tool_with_state;

    let data = tempfile::tempdir().expect("data dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(data.path());
    let mcp_settings = data.path().join("desktop_settings.json");
    fs::write(
        &mcp_settings,
        r#"{"mcp":{"enabled":true,"full_control":true}}"#,
    )
    .expect("write mcp settings");
    let state = state.with_mcp_settings(&mcp_settings);

    seed_folder(&state, 1, None, "Public", None);
    seed_folder(&state, 2, None, "LaterLocked", None);
    seed_item(
        &state,
        10,
        "ITM00010",
        "target-item",
        "png",
        &[],
        &[FolderId(2)],
    );
    seed_item(
        &state,
        11,
        "ITM00011",
        "public-item",
        "png",
        &[],
        &[FolderId(1)],
    );
    state.hydrate_index().expect("hydrate index");
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. Apply an undoable change set via MCP BEFORE folder 2 is locked.
    let applied = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_apply_change_set".into(),
            arguments: json!({
                "summary": "Rate item before lock",
                "ops": [phoenix_core::ChangeOp::SetRating {
                    item_id: ItemId(10),
                    rating: 4,
                }]
            }),
        },
    );
    assert!(applied.ok, "{applied:?}");
    let cs_id = applied.payload["change_set_id"].as_u64().expect("cs id");

    // Also run a phone `batch-*` edit on item 10 before locking folder 2.
    let (st, batch_reply) = post_as(
        addr,
        "/api/item/update-matching",
        PHONE,
        json!({ "folderId": "2", "action": "favorite", "expected": 1 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{batch_reply}");
    let batch_id = batch_reply["data"]["changeSetId"]
        .as_str()
        .expect("batch id")
        .to_string();
    // Wait briefly for the 1-item batch worker to finish.
    for _ in 0..100 {
        let (_, status) = get_authed_json(
            addr,
            &format!("/api/changeset/status?changeSetId={batch_id}"),
            PHONE,
        )
        .await;
        if status["data"]["status"] == "complete" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // 2. Now password-protect folder 2.
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"undo-pass\"}' WHERE id = 2;",
    );

    // Batched M5 check verifies item 10 is locked while item 11 is unlocked.
    {
        let db = state.read_db().expect("read_db");
        let locked = state
            .locked_item_ids_among(&db, None, &[ItemId(10), ItemId(11)])
            .expect("batch lock check");
        assert!(locked.contains(&ItemId(10)));
        assert!(!locked.contains(&ItemId(11)));
    }

    // 3. MCP undo MUST be refused while folder 2 is password-protected.
    let mcp_undo = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_undo_change_set".into(),
            arguments: json!({ "change_set_id": cs_id }),
        },
    );
    assert!(!mcp_undo.ok, "MCP undo must be refused on locked item");
    assert_eq!(mcp_undo.payload["error"], "forbidden");

    // 4. HTTP undo (numeric changeSetId and `batch-*` key) MUST also be refused with 403.
    let (st, http_undo) = post_as(
        addr,
        "/api/changeset/undo",
        LOCAL,
        json!({ "changeSetId": cs_id }),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{http_undo}");

    let (st, batch_undo) = post_as(
        addr,
        "/api/changeset/undo",
        PHONE,
        json!({ "changeSetId": batch_id }),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{batch_undo}");

    // 5. After unlocking folder 2 in `LOCAL`'s session, `LOCAL` can undo the change set, while
    // MCP remains strictly forbidden even if another folder/session is unlocked.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "2", "password": "undo-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let mcp_undo_still_blocked = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_undo_change_set".into(),
            arguments: json!({ "change_set_id": cs_id }),
        },
    );
    assert!(!mcp_undo_still_blocked.ok);
    let (st, http_undo_ok) = post_as(
        addr,
        "/api/changeset/undo",
        LOCAL,
        json!({ "changeSetId": cs_id }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{http_undo_ok}");
}

#[tokio::test]
async fn unlocked_item_list_library_info_etag_lock_generation_and_session_ttl_revocation() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, None, "Public", None);
    seed_folder(&state, 2, None, "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"open-sesame\"}' WHERE id = 2;",
    );
    seed_item(
        &state,
        10,
        "PUB00001",
        "public-item",
        "png",
        &[],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        20,
        "VLT00001",
        "vault-item",
        "png",
        &[],
        &[FolderId(2)],
    );
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let client = reqwest::Client::new();

    // 1. `/api/library/info` and `/api/sync/delta` expose matching `lockGeneration`.
    let info_resp = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .header("Authorization", format!("Bearer {PHONE}"))
        .send()
        .await
        .expect("library info");
    assert_eq!(info_resp.status(), StatusCode::OK);
    let etag_locked = info_resp
        .headers()
        .get("etag")
        .expect("etag")
        .to_str()
        .unwrap()
        .to_string();
    let info_json: Value = info_resp.json().await.expect("info json");
    let lock_gen_1 = info_json["data"]["lockGeneration"]
        .as_str()
        .expect("lockGeneration in library/info")
        .to_string();
    let (st, delta_json) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(delta_json["data"]["lockGeneration"], lock_gen_1);

    // Conditional request with ETag returns 304 while still locked.
    let not_mod = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .header("Authorization", format!("Bearer {PHONE}"))
        .header("If-None-Match", &etag_locked)
        .send()
        .await
        .expect("conditional info");
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

    // 2. Unlock folder 2 -> positive `/api/item/list` returns vault item & `/api/library/info` ETag changes!
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "2", "password": "open-sesame" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, list_unlocked) = get_authed_json(addr, "/api/item/list", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{list_unlocked}");
    let listed_ids: Vec<&str> = list_unlocked["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert!(
        listed_ids.contains(&"VLT00001") && listed_ids.contains(&"PUB00001"),
        "unlocked session item/list must return vault item: {listed_ids:?}"
    );

    let info_after_unlock = client
        .get(rpc_url(addr, "/api/library/info?mobile=1"))
        .header("Authorization", format!("Bearer {PHONE}"))
        .header("If-None-Match", &etag_locked)
        .send()
        .await
        .expect("info after unlock");
    assert_eq!(
        info_after_unlock.status(),
        StatusCode::OK,
        "library/info ETag must change after unlock"
    );
    let etag_unlocked = info_after_unlock
        .headers()
        .get("etag")
        .expect("etag")
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(etag_locked, etag_unlocked);

    // 3. Idle TTL expiry relocks the session automatically.
    state.set_session_unlock_ttl(std::time::Duration::from_millis(60));
    tokio::time::sleep(std::time::Duration::from_millis(85)).await;
    let (st, list_after_ttl) = get_authed_json(addr, "/api/item/list", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    let ids_after_ttl: Vec<&str> = list_after_ttl["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert_eq!(
        ids_after_ttl,
        vec!["PUB00001"],
        "idle TTL expiry must relock folder"
    );

    // 4. Token revocation drops an unlocked session immediately.
    state.set_session_unlock_ttl(std::time::Duration::from_secs(60));
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "2", "password": "open-sesame" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    state.revoke_token(PHONE);
    let (st, _) = get_authed_json(addr, "/api/item/info?id=VLT00001", PHONE).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // 5. Removing password changes `lockGeneration` in both `/api/library/info` and `/api/sync/delta`.
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = NULL WHERE id = 2;",
    );
    let (st, info_unprotected) = get_authed_json(addr, "/api/library/info?mobile=1", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    let lock_gen_2 = info_unprotected["data"]["lockGeneration"]
        .as_str()
        .expect("lockGeneration")
        .to_string();
    assert_ne!(lock_gen_1, lock_gen_2);
    let (st, delta_unprotected) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(delta_unprotected["data"]["lockGeneration"], lock_gen_2);

    // 6. Unauthenticated tokenless router does not allow unlocking into a shared session.
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"open-sesame\"}' WHERE id = 2;",
    );
    let open_addr = spawn_router(build_router(state.clone())).await;
    let resp = client
        .post(rpc_url(open_addr, "/api/folder/unlock"))
        .json(&json!({ "id": "2", "password": "open-sesame" }))
        .send()
        .await
        .expect("tokenless unlock");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn sync_delta_emits_tombstone_when_item_moves_into_locked_folder_without_leaking_metadata() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("F_PUBLIC"), "Public", None);
    seed_folder(&state, 2, Some("F_VAULT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"secret-1\"}' WHERE id = 2;
         UPDATE schema_meta SET value = '0' WHERE key = 'tombstones_since_ms';",
    );
    seed_item(
        &state,
        10,
        "PUB00010",
        "public-stays",
        "png",
        &[],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        11,
        "MOV00011",
        "secret-sensitive-title",
        "png",
        &["sensitive-tag"],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        12,
        "VLT00012",
        "already-in-vault",
        "png",
        &[],
        &[FolderId(2)],
    );
    sql(
        &state,
        "UPDATE items SET modified_at_ms = 100 WHERE id IN (10, 11, 12);",
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. Fresh full sync (`since` omitted): excludes vault item 12 AND does NOT leak its ID in `deletedIds`.
    let (st, initial) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{initial}");
    let init_data = &initial["data"];
    let init_ids: Vec<&str> = init_data["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert_eq!(init_ids, vec!["PUB00010", "MOV00011"]);
    assert_eq!(init_data["deletedIds"], json!([]));
    assert_eq!(init_data["protectedFolderIds"], json!(["F_VAULT"]));
    let cursor_since = init_data["nextSince"].as_i64().unwrap();
    let cursor_after = init_data["nextAfterId"].as_u64().unwrap();
    let lock_gen_initial = init_data["lockGeneration"].as_str().unwrap().to_string();

    // 2. Move previously synced item 11 into the existing locked folder (and bump `modified_at_ms`).
    //    `lockGeneration` stays identical because folder topology did not change.
    sql(
        &state,
        "DELETE FROM item_folders WHERE item_id = 11;
         INSERT INTO item_folders (item_id, folder_id, position) VALUES (11, 2, 0);
         UPDATE items SET modified_at_ms = 250 WHERE id = 11;",
    );

    let (st, delta) = get_authed_json(
        addr,
        &format!("/api/sync/delta?since={cursor_since}&afterId={cursor_after}"),
        PHONE,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{delta}");
    let delta_data = &delta["data"];
    assert_eq!(delta_data["lockGeneration"], lock_gen_initial);
    assert_eq!(delta_data["items"], json!([]));
    assert_eq!(delta_data["deletedIds"], json!(["MOV00011"]));
    assert_eq!(delta_data["nextSince"], json!(250));
    assert_eq!(delta_data["nextAfterId"], json!(0));
    assert_eq!(delta_data["hasMore"], json!(false));

    // Verify ZERO metadata about the moved protected item appears anywhere in the JSON payload.
    let serialized = delta.to_string();
    assert!(!serialized.contains("secret-sensitive-title"));
    assert!(!serialized.contains("sensitive-tag"));

    // 3. Subsequent poll at the advanced cursor does not repeat the tombstone.
    let (st, drained) = get_authed_json(addr, "/api/sync/delta?since=250&afterId=0", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{drained}");
    assert_eq!(drained["data"]["items"], json!([]));
    assert_eq!(drained["data"]["deletedIds"], json!([]));
    assert_eq!(drained["data"]["nextSince"], json!(250));
    assert_eq!(drained["data"]["nextAfterId"], json!(0));

    // 4. Modifying an item that was ALREADY in the vault (`VLT00012`) must NOT leak its ID in
    //    `deletedIds`; only public item `PUB00010` arrives.
    sql(
        &state,
        "UPDATE items SET modified_at_ms = 300 WHERE id = 12;
         UPDATE items SET modified_at_ms = 350 WHERE id = 10;",
    );
    let (st, page1) =
        get_authed_json(addr, "/api/sync/delta?since=250&afterId=0&limit=1", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{page1}");
    assert_eq!(page1["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(page1["data"]["items"][0]["id"], json!("PUB00010"));
    assert_eq!(page1["data"]["deletedIds"], json!([]));
    assert_eq!(page1["data"]["hasMore"], json!(false));
    assert_eq!(page1["data"]["nextSince"], json!(350));
    assert_eq!(page1["data"]["nextAfterId"], json!(10));
}

#[tokio::test]
async fn lock_generation_tracks_protected_topology_only_and_ignores_password_rotation() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_V1"), "Vault 1", None);
    seed_folder(&state, 3, Some("F_V2"), "Vault 2", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"alpha-pass\"}' WHERE id = 2;",
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    let (_, info_before) = get_authed_json(addr, "/api/library/info?mobile=1", PHONE).await;
    let (_, delta_before) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    let gen_before = info_before["data"]["lockGeneration"]
        .as_str()
        .expect("lockGeneration")
        .to_string();
    assert_eq!(delta_before["data"]["lockGeneration"], gen_before);
    assert_eq!(delta_before["data"]["protectedFolderIds"], json!(["F_V1"]));

    // 1. Rotating password on an already-protected folder MUST NOT change `lockGeneration` or `protectedFolderIds`.
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"beta-rotated-pass\"}' WHERE id = 2;",
    );
    let (_, info_rotated) = get_authed_json(addr, "/api/library/info?mobile=1", PHONE).await;
    let (_, delta_rotated) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    assert_eq!(
        info_rotated["data"]["lockGeneration"], gen_before,
        "password rotation must not change topology lockGeneration"
    );
    assert_eq!(delta_rotated["data"]["lockGeneration"], gen_before);
    assert_eq!(delta_rotated["data"]["protectedFolderIds"], json!(["F_V1"]));

    // 2. Temporary session unlock/relock MUST NOT change `lockGeneration` or `protectedFolderIds`.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "2", "password": "beta-rotated-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (_, delta_unlocked) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    assert_eq!(delta_unlocked["data"]["lockGeneration"], gen_before);
    assert_eq!(
        delta_unlocked["data"]["protectedFolderIds"],
        json!(["F_V1"])
    );

    // 3. Locking a second folder changes `lockGeneration` and adds it to `protectedFolderIds`.
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"gamma-pass\"}' WHERE id = 3;",
    );
    let (_, delta_expanded) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    let gen_expanded = delta_expanded["data"]["lockGeneration"]
        .as_str()
        .expect("lockGeneration")
        .to_string();
    assert_ne!(gen_expanded, gen_before);
    assert_eq!(
        delta_expanded["data"]["protectedFolderIds"],
        json!(["F_V1", "F_V2"])
    );

    // 4. Unprotecting folder 3 returns to the exact previous topology digest.
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = NULL WHERE id = 3;",
    );
    let (_, delta_shrunk) = get_authed_json(addr, "/api/sync/delta", PHONE).await;
    assert_eq!(delta_shrunk["data"]["lockGeneration"], gen_before);
    assert_eq!(delta_shrunk["data"]["protectedFolderIds"], json!(["F_V1"]));
}

#[tokio::test]
async fn multi_page_full_sync_never_leaks_protected_ids_and_advances_final_cursor() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VAULT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"vault-secret\"}' WHERE id = 2;
         UPDATE schema_meta SET value = '0' WHERE key = 'tombstones_since_ms';",
    );
    // Interleave protected vault items BEFORE (t=50), BETWEEN (t=150), and AFTER (t=250) public items.
    seed_item(
        &state,
        1,
        "VLT00001",
        "v-before",
        "png",
        &[],
        &[FolderId(2)],
    );
    seed_item(&state, 2, "PUB00002", "p-first", "png", &[], &[FolderId(1)]);
    seed_item(&state, 3, "VLT00003", "v-mid", "png", &[], &[FolderId(2)]);
    seed_item(
        &state,
        4,
        "PUB00004",
        "p-second",
        "png",
        &[],
        &[FolderId(1)],
    );
    seed_item(&state, 5, "VLT00005", "v-after", "png", &[], &[FolderId(2)]);
    sql(
        &state,
        "UPDATE items SET modified_at_ms = 50 WHERE id = 1;
         UPDATE items SET modified_at_ms = 100 WHERE id = 2;
         UPDATE items SET modified_at_ms = 150 WHERE id = 3;
         UPDATE items SET modified_at_ms = 200 WHERE id = 4;
         UPDATE items SET modified_at_ms = 250 WHERE id = 5;",
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Page 1 of full sync (`fullSync=1&limit=1`): returns only PUB00002, zero protected IDs.
    let (st, p1) = get_authed_json(addr, "/api/sync/delta?limit=1&fullSync=1", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{p1}");
    assert_eq!(p1["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(p1["data"]["items"][0]["id"], json!("PUB00002"));
    assert_eq!(p1["data"]["deletedIds"], json!([]));
    assert_eq!(p1["data"]["hasMore"], json!(true));
    let p1_since = p1["data"]["nextSince"].as_i64().unwrap();
    let p1_after = p1["data"]["nextAfterId"].as_u64().unwrap();
    assert_eq!((p1_since, p1_after), (100, 2));

    // Page 2 of full sync (`since=100&afterId=2&limit=1&fullSync=1`): skips VLT00003 and VLT00005
    // without emitting them in `deletedIds`, and advances final cursor past VLT00005 (250, 5)!
    let (st, p2) = get_authed_json(
        addr,
        &format!("/api/sync/delta?limit=1&since={p1_since}&afterId={p1_after}&fullSync=1"),
        PHONE,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{p2}");
    assert_eq!(p2["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(p2["data"]["items"][0]["id"], json!("PUB00004"));
    assert_eq!(p2["data"]["deletedIds"], json!([]));
    assert_eq!(p2["data"]["hasMore"], json!(false));
    let final_since = p2["data"]["nextSince"].as_i64().unwrap();
    let final_after = p2["data"]["nextAfterId"].as_u64().unwrap();
    assert_eq!((final_since, final_after), (250, 0));

    // Verify no protected item ID appeared anywhere across both full-sync pages.
    let combined = format!("{p1}{p2}");
    for secret_id in ["VLT00001", "VLT00003", "VLT00005"] {
        assert!(!combined.contains(secret_id), "leaked {secret_id}");
    }

    // Subsequent incremental poll (no `fullSync`) sees zero bogus tombstones.
    let (st, inc1) = get_authed_json(
        addr,
        &format!("/api/sync/delta?since={final_since}&afterId={final_after}&checkTombstones=1"),
        PHONE,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{inc1}");
    assert_eq!(inc1["data"]["items"], json!([]));
    assert_eq!(inc1["data"]["deletedIds"], json!([]));

    // Moving PUB00002 into the locked folder afterwards emits ONLY PUB00002 in `deletedIds`.
    sql(
        &state,
        "DELETE FROM item_folders WHERE item_id = 2;
         INSERT INTO item_folders (item_id, folder_id, position) VALUES (2, 2, 0);
         UPDATE items SET modified_at_ms = 300 WHERE id = 2;",
    );
    let (st, inc2) = get_authed_json(
        addr,
        &format!("/api/sync/delta?since={final_since}&afterId={final_after}&checkTombstones=1"),
        PHONE,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{inc2}");
    assert_eq!(inc2["data"]["items"], json!([]));
    assert_eq!(inc2["data"]["deletedIds"], json!(["PUB00002"]));
}

#[tokio::test]
async fn board_api_crud_auth_read_only_validation_and_locked_folder_redaction() {
    use phoenix_core::board::{BoardItem, Moodboard, save_boards};
    use sha2::Digest as _;

    let dir = tempfile::tempdir().expect("temp dir");
    let state = DaemonState::open_in_memory()
        .expect("state")
        .with_data_dir(dir.path());
    seed_folder(&state, 1, None, "Public", None);
    seed_folder(&state, 2, None, "Vault", None);
    let sha_hex: String = sha2::Sha256::digest(b"vault-pass")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    sql(
        &state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"{sha_hex}\"}}' WHERE id = 2;"
        ),
    );
    seed_item(
        &state,
        10,
        "PUB00001",
        "public-ref",
        "png",
        &[],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        20,
        "VLT00001",
        "secret-ref",
        "png",
        &[],
        &[FolderId(2)],
    );
    state.hydrate_index().expect("hydrate");

    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let client = reqwest::Client::new();

    // 1. Auth required on LAN router for list, save, and delete, and on loopback for mutations.
    for (method, path) in [
        ("GET", "/api/board/list"),
        ("POST", "/api/board/save"),
        ("POST", "/api/board/delete"),
    ] {
        let req = match method {
            "GET" => client.get(rpc_url(addr, path)),
            _ => client.post(rpc_url(addr, path)).json(&json!({})),
        };
        let status = req.send().await.expect("unauth request").status();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }

    let loopback_addr = spawn_router(crate::http::build_router_with_auth(
        state.clone(),
        Some(LOCAL.to_string()),
    ))
    .await;
    for path in ["/api/board/save", "/api/board/delete"] {
        let status = client
            .post(rpc_url(loopback_addr, path))
            .json(&json!({}))
            .send()
            .await
            .expect("loopback unauth")
            .status();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "loopback {path}");
    }

    // Browser extension CORS exclusion: /api/board/* must reject extension origins with 403
    // (both OPTIONS preflight and direct requests, even with valid bearer token).
    let ext_origin = "chrome-extension://abcdefghijklmnop";
    for (method, path) in [
        ("OPTIONS", "/api/board/list"),
        ("GET", "/api/board/list"),
        ("POST", "/api/board/save"),
        ("POST", "/api/board/delete"),
    ] {
        let req = match method {
            "OPTIONS" => client
                .request(reqwest::Method::OPTIONS, rpc_url(loopback_addr, path))
                .header("Access-Control-Request-Method", "POST"),
            "GET" => client.get(rpc_url(loopback_addr, path)),
            _ => client.post(rpc_url(loopback_addr, path)).json(&json!({})),
        };
        let resp = req
            .header("Origin", ext_origin)
            .header("Authorization", format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("extension origin probe");
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "extension origin must be rejected on {method} {path}"
        );
        assert!(
            resp.headers().get("access-control-allow-origin").is_none(),
            "no ACAO header on {method} {path}"
        );
    }

    // 2. Empty initial list.
    let (status, empty) = get_authed_json(addr, "/api/board/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    assert_eq!(empty["data"], json!([]));

    // 3. Create a moodboard via POST /api/board/save (without explicit id -> server generates one),
    // including a non-destructive crop rectangle that must round-trip through GET /api/board/list.
    let expected_crop = json!({ "x": 8192, "y": 4096, "w": 32768, "h": 49152 });
    let (status, created) = post_as(
        addr,
        "/api/board/save",
        LOCAL,
        json!({
            "name": "Character Sheet",
            "viewport_x": -40.0,
            "viewport_y": 10.0,
            "viewport_zoom": 1.25,
            "background_hex": "#1A1B1E",
            "items": [{
                "id": "bi-pub",
                "item_id": "PUB00001",
                "x": 10.0,
                "y": 20.0,
                "width": 300.0,
                "height": 200.0,
                "z_index": 1,
                "flip_h": true,
                "grayscale": false,
                "rotation_deg": 0.0,
                "opacity": 1.0,
                "note": "Front pose",
                "crop": expected_crop
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let board_id = created["data"]["board"]["id"]
        .as_str()
        .expect("generated board id")
        .to_string();
    assert!(!board_id.is_empty());
    assert_eq!(created["data"]["board"]["items"][0]["crop"], expected_crop);

    let (status, listed_with_crop) = get_authed_json(addr, "/api/board/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{listed_with_crop}");
    assert_eq!(
        listed_with_crop["data"][0]["items"][0]["crop"],
        expected_crop
    );

    // 4. Validation rejects invalid zoom, unsafe IDs, invalid crops, sticky-note crops, and locked item injection.
    let (status, bad_crop_zero) = post_as(
        addr,
        "/api/board/save",
        LOCAL,
        json!({
            "id": "ok-crop-zero",
            "name": "Bad Crop Zero",
            "items": [{
                "id": "bi-1",
                "item_id": "PUB00001",
                "x": 0.0,
                "y": 0.0,
                "width": 100.0,
                "height": 100.0,
                "crop": { "x": 0, "y": 0, "w": 0, "h": 1000 }
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_crop_zero}");

    let (status, bad_crop_oob) = post_as(
        addr,
        "/api/board/save",
        LOCAL,
        json!({
            "id": "ok-crop-oob",
            "name": "Bad Crop OOB",
            "items": [{
                "id": "bi-1",
                "item_id": "PUB00001",
                "x": 0.0,
                "y": 0.0,
                "width": 100.0,
                "height": 100.0,
                "crop": { "x": 40000, "y": 0, "w": 30000, "h": 1000 }
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_crop_oob}");

    let (status, bad_crop_sticky) = post_as(
        addr,
        "/api/board/save",
        LOCAL,
        json!({
            "id": "ok-crop-sticky",
            "name": "Bad Crop Sticky",
            "items": [{
                "id": "bi-note",
                "item_id": "board-note",
                "x": 0.0,
                "y": 0.0,
                "width": 240.0,
                "height": 160.0,
                "note": "Sticky",
                "crop": { "x": 0, "y": 0, "w": 32768, "h": 32768 }
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_crop_sticky}");

    let (status, bad_zoom) = post_as(
        addr,
        "/api/board/save",
        LOCAL,
        json!({ "id": "ok-id", "name": "Bad", "viewport_zoom": 999.0, "items": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_zoom}");

    let (status, bad_id) = post_as(
        addr,
        "/api/board/save",
        LOCAL,
        json!({ "id": "../oops", "name": "Bad", "items": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_id}");

    let (status, locked_inject) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({
            "name": "Probe",
            "items": [{
                "id": "bi-sec",
                "item_id": "VLT00001",
                "x": 0.0,
                "y": 0.0,
                "width": 200.0,
                "height": 200.0,
                "z_index": 1
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{locked_inject}");

    // 5. Locked-folder privacy redaction: place both public + vault items on disk (e.g. desktop
    // saved while unlocked or before locking folder 2) and verify GET /api/board/list redacts
    // ONLY the locked item.
    let seeded_board = Moodboard {
        id: board_id.clone(),
        name: "Mixed Board".to_string(),
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        viewport_x: 0.0,
        viewport_y: 0.0,
        viewport_zoom: 1.0,
        background_hex: None,
        items: vec![
            BoardItem {
                id: "bi-pub".to_string(),
                item_id: "PUB00001".to_string(),
                x: 0.0,
                y: 0.0,
                width: 240.0,
                height: 180.0,
                z_index: 1,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "bi-vlt".to_string(),
                item_id: "VLT00001".to_string(),
                x: 260.0,
                y: 0.0,
                width: 240.0,
                height: 180.0,
                z_index: 2,
                flip_h: false,
                grayscale: true,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: Some("Vault secret".to_string()),
                crop: None,
            },
        ],
    };
    save_boards(dir.path(), &[seeded_board]).expect("seed boards.json");

    let (status, list_locked) = get_authed_json(addr, "/api/board/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{list_locked}");
    let listed_items = list_locked["data"][0]["items"].as_array().expect("items");
    assert_eq!(listed_items.len(), 1, "{list_locked}");
    assert_eq!(listed_items[0]["item_id"], "PUB00001");

    // Deleting a board that still contains a locked-folder item is refused with 403 Forbidden.
    let (status, locked_del) =
        post_as(addr, "/api/board/delete", PHONE, json!({ "id": board_id })).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{locked_del}");

    // Updating the board while locked preserves the hidden locked item unconditionally — even if
    // the caller reuses the locked item's placement ID (`bi-vlt`), the incoming item is remapped.
    let (status, updated) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({
            "id": board_id,
            "name": "Mixed Board Renamed",
            "viewport_x": 0.0,
            "viewport_y": 0.0,
            "viewport_zoom": 1.0,
            "items": [{
                "id": "bi-vlt",
                "item_id": "PUB00001",
                "x": 50.0,
                "y": 0.0,
                "width": 240.0,
                "height": 180.0,
                "z_index": 1
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let updated_items = updated["data"]["board"]["items"].as_array().unwrap();
    assert_eq!(updated_items.len(), 1);
    assert_ne!(
        updated_items[0]["id"], "bi-vlt",
        "colliding public placement ID must be remapped to preserve hidden locked item"
    );

    // Unlocking folder 2 for PHONE reveals both items (including the preserved locked item).
    let (status, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "2", "password": "vault-pass" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, list_unlocked) = get_authed_json(addr, "/api/board/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{list_unlocked}");
    let unlocked_items = list_unlocked["data"][0]["items"].as_array().unwrap();
    assert_eq!(unlocked_items.len(), 2, "{list_unlocked}");
    assert!(
        unlocked_items
            .iter()
            .any(|it| it["id"] == "bi-vlt" && it["item_id"] == "VLT00001"),
        "preserved locked item must remain intact: {list_unlocked}"
    );

    // 6. Read-Only Mode blocks save and delete with 423 Locked.
    let ro_state = DaemonState::open_in_memory()
        .expect("ro state")
        .with_data_dir(dir.path())
        .with_mcp_settings(settings_file(dir.path(), r#"{ "read_only_mode": true }"#));
    let ro_addr = spawn_router(lan_router(ro_state, None)).await;
    let (status, ro_save) = post_as(
        ro_addr,
        "/api/board/save",
        LOCAL,
        json!({ "name": "Blocked", "items": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED, "{ro_save}");
    let (status, ro_del) = post_as(
        ro_addr,
        "/api/board/delete",
        LOCAL,
        json!({ "id": board_id }),
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED, "{ro_del}");

    // 7. Delete succeeds for the unlocked PHONE session; deleting again is 404.
    let (status, deleted) =
        post_as(addr, "/api/board/delete", PHONE, json!({ "id": board_id })).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["data"]["deleted"]["id"], board_id);
    assert_eq!(deleted["data"]["undoable"], false);

    let (status, missing) =
        post_as(addr, "/api/board/delete", LOCAL, json!({ "id": board_id })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");

    let (status, after_del) = get_authed_json(addr, "/api/board/list", PHONE).await;
    assert_eq!(status, StatusCode::OK, "{after_del}");
    assert_eq!(after_del["data"], json!([]));
}

#[tokio::test]
async fn folder_unlock_enforces_shared_argon2_bounds_and_subfolder_chain_relock() {
    use argon2::password_hash::{PasswordHasher as _, SaltString};

    let state = DaemonState::open_in_memory().expect("open state");
    let salt = SaltString::from_b64("c2FsdHlzYWx0eXNhbHQ").expect("salt");
    let hash_for = |m_kib: u32, pw: &str| {
        let params = argon2::Params::new(m_kib, 1, 1, None).expect("argon2 params");
        argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password(pw.as_bytes(), &salt)
            .expect("hash password")
            .to_string()
    };

    // 1. Folder 10: below 1 MiB floor (512 KiB) -> rejected by daemon & shared policy.
    // 2. Folder 11: 128 MiB (> old 64 MiB daemon cap, <= 256 MiB unified cap) -> accepted!
    // 3. Folder 12: crafted > 256 MiB -> rejected without allocating.
    // 4. Folder 20 -> 21 (plain subfolder) -> 22 (nested vault) + 23 (unrelated vault) for chain relock.
    seed_folder(&state, 10, None, "TooCheap", None);
    seed_folder(&state, 11, None, "HighMem128", None);
    seed_folder(&state, 12, None, "OverCap", None);
    seed_folder(&state, 20, None, "OuterVault", None);
    seed_folder(&state, 21, None, "PlainChild", Some(FolderId(20)));
    seed_folder(&state, 22, None, "InnerVault", Some(FolderId(21)));
    seed_folder(&state, 23, None, "OtherVault", None);

    let phc_too_cheap = hash_for(512, "cheap-pass");
    let phc_128_mib = hash_for(128 * 1024, "big-mem-pass");
    let phc_over_cap = format!(
        "$argon2id$v=19$m={},t=1,p=1$c2FsdHlzYWx0eXNhbHQ$aGFzaGhhc2hoYXNoaGFzaGhhc2hoYXNoaGFzaGhh",
        phoenix_core::folder_lock::FOLDER_ARGON2_MAX_M_COST_KIB + 8
    );
    let phc_1_mib = hash_for(1024, "outer-pass");
    let phc_inner = hash_for(1024, "inner-pass");
    let phc_other = hash_for(1024, "other-pass");

    sql(
        &state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"{phc_too_cheap}\"}}' WHERE id = 10;
             UPDATE folders SET eagle_extra_json = '{{\"password\":\"{phc_128_mib}\"}}' WHERE id = 11;
             UPDATE folders SET eagle_extra_json = '{{\"password\":\"{phc_over_cap}\"}}' WHERE id = 12;
             UPDATE folders SET eagle_extra_json = '{{\"password\":\"{phc_1_mib}\"}}' WHERE id = 20;
             UPDATE folders SET eagle_extra_json = '{{\"password\":\"{phc_inner}\"}}' WHERE id = 22;
             UPDATE folders SET eagle_extra_json = '{{\"password\":\"{phc_other}\"}}' WHERE id = 23;"
        ),
    );

    // Direct verifier parity check between DaemonState and phoenix_core.
    for (verifier, pw, expected) in [
        (phc_too_cheap.as_str(), "cheap-pass", false),
        (phc_128_mib.as_str(), "big-mem-pass", true),
        (phc_over_cap.as_str(), "whatever", false),
        (phc_1_mib.as_str(), "outer-pass", true),
    ] {
        assert_eq!(
            DaemonState::verify_folder_password(verifier, pw),
            expected,
            "daemon mismatch for verifier {verifier}"
        );
        assert_eq!(
            DaemonState::verify_folder_password(verifier, pw),
            phoenix_core::folder_lock::verify_folder_password(verifier, pw)
        );
    }

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "10", "password": "cheap-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "below 1 MiB must be rejected");

    let (st, body) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "11", "password": "big-mem-pass" }),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "128 MiB Argon2id verifier must succeed: {body}"
    );
    assert_eq!(body["data"]["isLocked"], false);

    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "12", "password": "any" }),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "above 256 MiB must be rejected");

    // Unlock OuterVault (20), InnerVault (22), and unrelated OtherVault (23).
    for (id, pw) in [
        ("20", "outer-pass"),
        ("22", "inner-pass"),
        ("23", "other-pass"),
    ] {
        let (st, body) = post_as(
            addr,
            "/api/folder/unlock",
            PHONE,
            json!({ "id": id, "password": pw }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "unlock {id}: {body}");
    }

    // Relocking plain subfolder 21 MUST chain-relock BOTH ancestor 20 AND nested vault 22,
    // while leaving unrelated vault 23 unlocked!
    let (st, locked_sub) = post_as(addr, "/api/folder/lock", PHONE, json!({ "id": "21" })).await;
    assert_eq!(st, StatusCode::OK, "{locked_sub}");
    assert_eq!(locked_sub["data"]["isLocked"], true);

    let phone_sid = DaemonState::session_id_for_token(PHONE);
    let snap = state
        .folder_lock_snapshot(&state.read_db().expect("read_db"))
        .expect("lock snapshot");
    let remaining_unlocked =
        state.unlocked_folders_for_session(Some(phone_sid), &snap.verifier_fingerprints);
    assert!(
        !remaining_unlocked.contains(&FolderId(20)),
        "outer ancestor must be re-locked"
    );
    assert!(
        !remaining_unlocked.contains(&FolderId(22)),
        "nested child vault must not stay silently unlocked"
    );
    assert!(
        remaining_unlocked.contains(&FolderId(23)),
        "unrelated vault must remain unlocked"
    );
}

#[tokio::test]
async fn rotating_or_clearing_folder_password_immediately_revokes_active_session_unlocks() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_V1"), "Vault 1", None);
    seed_folder(&state, 3, Some("F_V2"), "Vault 2", None);
    let hash_phc = |plain: &str| {
        use argon2::password_hash::{PasswordHasher as _, SaltString};
        let salt = SaltString::encode_b64(b"0123456789abcdef").expect("salt");
        let params = argon2::Params::new(1024, 1, 1, None).expect("argon2 params");
        argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password(plain.as_bytes(), &salt)
            .expect("hash password")
            .to_string()
    };
    let v1_old_phc = hash_phc("old-vault-pass");
    let v1_new_phc = hash_phc("new-vault-pass");
    let v2_phc = hash_phc("vault-two-pass");
    {
        let db = state.lock_db().expect("db");
        db.conn()
            .execute(
                "UPDATE folders SET eagle_extra_json = ?1 WHERE id = 2",
                [json!({ "password": v1_old_phc }).to_string()],
            )
            .expect("set v1 old pw");
        db.conn()
            .execute(
                "UPDATE folders SET eagle_extra_json = ?1 WHERE id = 3",
                [json!({ "password": v2_phc }).to_string()],
            )
            .expect("set v2 pw");
    }
    seed_item(&state, 10, "I_V1", "Secret One", "png", &[], &[FolderId(2)]);
    seed_item(&state, 11, "I_V2", "Secret Two", "png", &[], &[FolderId(3)]);

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Unlock BOTH Vault 1 and Vault 2 for PHONE session.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "2", "password": "old-vault-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "3", "password": "vault-two-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Verify both items are accessible while unlocked.
    let (st, _) = get_authed_json(addr, "/api/item/info?id=I_V1", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = get_authed_json(addr, "/api/item/info?id=I_V2", PHONE).await;
    assert_eq!(st, StatusCode::OK);

    // Rotate Vault 1's password directly in SQLite (simulating owner rotating password).
    {
        let db = state.lock_db().expect("db");
        db.conn()
            .execute(
                "UPDATE folders SET eagle_extra_json = ?1 WHERE id = 2",
                [json!({ "password": v1_new_phc }).to_string()],
            )
            .expect("rotate v1 pw");
    }

    // Very first post-rotation `GET /api/library/info` must prune Vault 1's stale grant and emit
    // the post-prune ETag so the immediate next conditional request hits 304 Not Modified.
    let client = reqwest::Client::new();
    let info_resp = client
        .get(format!("http://{addr}/api/library/info?mobile=1"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("library/info after rotation");
    assert_eq!(info_resp.status(), StatusCode::OK);
    let info_etag = info_resp
        .headers()
        .get(axum::http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("library/info ETag")
        .to_string();
    let info_304 = client
        .get(format!("http://{addr}/api/library/info?mobile=1"))
        .bearer_auth(PHONE)
        .header(axum::http::header::IF_NONE_MATCH, &info_etag)
        .send()
        .await
        .expect("conditional library/info");
    assert_eq!(
        info_304.status(),
        StatusCode::NOT_MODIFIED,
        "post-rotation /api/library/info ETag must immediately hit 304 Not Modified"
    );

    // The VERY NEXT request for Vault 1's item MUST fail closed with uniform 404 (no TTL wait!),
    // while Vault 2's unrelated unlock remains valid.
    let (st, _) = get_authed_json(addr, "/api/item/info?id=I_V1", PHONE).await;
    assert_eq!(
        st,
        StatusCode::NOT_FOUND,
        "rotating Vault 1 password must immediately revoke active session unlock"
    );
    let (st, _) = get_authed_json(addr, "/api/item/info?id=I_V2", PHONE).await;
    assert_eq!(
        st,
        StatusCode::OK,
        "unrelated Vault 2 unlock must remain valid"
    );

    // Re-unlock Vault 1 with the rotated password, then rotate again and hit `GET /api/folder/list`
    // FIRST so we also verify `/api/folder/list` emits the post-prune ETag immediately.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "2", "password": "new-vault-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = get_authed_json(addr, "/api/item/info?id=I_V1", PHONE).await;
    assert_eq!(st, StatusCode::OK);

    let v1_third_phc = hash_phc("third-vault-pass");
    {
        let db = state.lock_db().expect("db");
        db.conn()
            .execute(
                "UPDATE folders SET eagle_extra_json = ?1 WHERE id = 2",
                [json!({ "password": v1_third_phc }).to_string()],
            )
            .expect("rotate v1 third pw");
    }
    let list_resp = client
        .get(format!("http://{addr}/api/folder/list"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("folder/list after rotation");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_etag = list_resp
        .headers()
        .get(axum::http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("folder/list ETag")
        .to_string();
    let list_304 = client
        .get(format!("http://{addr}/api/folder/list"))
        .bearer_auth(PHONE)
        .header(axum::http::header::IF_NONE_MATCH, &list_etag)
        .send()
        .await
        .expect("conditional folder/list");
    assert_eq!(
        list_304.status(),
        StatusCode::NOT_MODIFIED,
        "post-rotation /api/folder/list ETag must immediately hit 304 Not Modified"
    );

    // Clear Vault 1's password, hit any endpoint so the cleared state is observed, then re-set
    // a password (even with the exact same plaintext verifier!): the old grant MUST NOT resurrect.
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"plain-reused\"}' WHERE id = 2;",
    );
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "2", "password": "plain-reused" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = get_authed_json(addr, "/api/item/info?id=I_V1", PHONE).await;
    assert_eq!(st, StatusCode::OK);

    // Clear password -> read once (revokes stale grant) -> re-set exact same verifier.
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = NULL WHERE id = 2;",
    );
    let (st, _) = get_authed_json(addr, "/api/item/info?id=I_V1", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"plain-reused\"}' WHERE id = 2;",
    );
    let (st, _) = get_authed_json(addr, "/api/item/info?id=I_V1", PHONE).await;
    assert_eq!(
        st,
        StatusCode::NOT_FOUND,
        "clearing and re-setting a folder password must not resurrect a revoked grant"
    );
}

#[tokio::test]
async fn lookup_media_with_protection_uses_single_data_version_and_preserves_cache_headers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    let db_path = data_dir.join("suzaku.db");
    let state = DaemonState::open(&db_path)
        .expect("open file-backed state")
        .with_data_dir(data_dir.clone());

    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_V1"), "Vault 1", None);
    seed_folder(&state, 3, Some("F_V2"), "Vault 2", None);
    seed_item(&state, 10, "I_PUB", "PublicImg", "png", &[], &[FolderId(1)]);
    seed_item(&state, 11, "I_V1", "VaultImg", "png", &[], &[FolderId(2)]);
    seed_item(
        &state,
        12,
        "I_BOTH",
        "DualVaultImg",
        "png",
        &[],
        &[FolderId(2), FolderId(3)],
    );

    // Seed tiny valid PNG thumbnails in uploads/<eagle_id>.info/ so GET /api/item/thumbnail serves 200.
    let mut png_bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
    img.write_to(
        &mut std::io::Cursor::new(&mut png_bytes),
        image::ImageFormat::Png,
    )
    .expect("encode png");
    for (eid, name) in [
        ("I_PUB", "PublicImg"),
        ("I_V1", "VaultImg"),
        ("I_BOTH", "DualVaultImg"),
    ] {
        let info = data_dir.join("uploads").join(format!("{eid}.info"));
        std::fs::create_dir_all(&info).expect("info dir");
        std::fs::write(info.join(format!("{name}_thumbnail.png")), &png_bytes)
            .expect("write thumb");
    }

    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let client = reqwest::Client::new();

    // 1. Zero locked folders: warm snapshot once, then verify each lookup runs at most 1 data_version query.
    let _ = crate::api::lookup_media_with_protection(&state, "I_PUB").expect("warm lookup");
    let dv_before = state.lock_data_version_query_count();
    let (_, _, prot_zero) =
        crate::api::lookup_media_with_protection(&state, "I_PUB").expect("zero-lock lookup");
    assert!(!prot_zero);
    assert_eq!(
        state.lock_data_version_query_count() - dv_before,
        1,
        "lookup_media_with_protection must run only 1 PRAGMA data_version check"
    );

    let dv_before = state.lock_data_version_query_count();
    let _ = crate::api::lookup_media(&state, "I_PUB").expect("zero-lock fast lookup");
    assert_eq!(
        state.lock_data_version_query_count() - dv_before,
        1,
        "lookup_media must run only 1 PRAGMA data_version check"
    );

    let resp = client
        .get(format!("http://{addr}/api/item/thumbnail?id=I_PUB"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("thumb zero-lock");
    assert_eq!(resp.status(), StatusCode::OK);
    let cc = resp
        .headers()
        .get(axum::http::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        !cc.contains("no-store"),
        "public item without locked folders should be cacheable, got {cc:?}"
    );

    // 2. Protect Vault 1 and Vault 2.
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"v1-pass\"}' WHERE id = 2;
         UPDATE folders SET eagle_extra_json = '{\"password\":\"v2-pass\"}' WHERE id = 3;",
    );
    // Warm the new snapshot once.
    let _ = crate::api::lookup_media_with_protection(&state, "I_PUB").expect("warm locked snap");

    // Public item with locked folders present: still 1 data_version check, protected=false, cacheable.
    let dv_before = state.lock_data_version_query_count();
    let (_, _, prot_pub) =
        crate::api::lookup_media_with_protection(&state, "I_PUB").expect("public lookup");
    assert!(!prot_pub);
    assert_eq!(state.lock_data_version_query_count() - dv_before, 1);

    // Locked vault item: uniform 404 Not Found, 1 data_version check.
    let dv_before = state.lock_data_version_query_count();
    assert!(crate::api::lookup_media_with_protection(&state, "I_V1").is_err());
    assert_eq!(state.lock_data_version_query_count() - dv_before, 1);

    let resp = client
        .get(format!("http://{addr}/api/item/thumbnail?id=I_V1"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("thumb locked");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // 3. Unlock ONLY Vault 1 for PHONE:
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "2", "password": "v1-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Vault 1 item now succeeds with `Cache-Control: no-store` and 1 data_version check!
    let dv_before = state.lock_data_version_query_count();
    let resp = client
        .get(format!("http://{addr}/api/item/thumbnail?id=I_V1"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("thumb unlocked v1");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "unlocked protected item must still carry Cache-Control: no-store"
    );
    assert_eq!(
        state.lock_data_version_query_count() - dv_before,
        1,
        "HTTP thumbnail for unlocked protected item must run only 1 PRAGMA data_version check"
    );

    // Dual-folder item (in unlocked Vault 1 AND still-locked Vault 2) MUST STILL fail closed (uniform 404)!
    let resp = client
        .get(format!("http://{addr}/api/item/thumbnail?id=I_BOTH"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("thumb dual vault");
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "item belonging to both an unlocked vault and a locked vault must remain hidden (uniform 404)"
    );
}

fn minimal_test_ttf_bytes(family: &str, subfamily: &str) -> Vec<u8> {
    fn push_u16(out: &mut Vec<u8>, v: u16) {
        out.extend_from_slice(&v.to_be_bytes());
    }
    fn push_i16(out: &mut Vec<u8>, v: i16) {
        out.extend_from_slice(&v.to_be_bytes());
    }
    fn push_u32(out: &mut Vec<u8>, v: u32) {
        out.extend_from_slice(&v.to_be_bytes());
    }
    fn rect_glyph(x_min: i16, y_min: i16, x_max: i16, y_max: i16) -> Vec<u8> {
        let mut g = Vec::new();
        push_i16(&mut g, 1);
        push_i16(&mut g, x_min);
        push_i16(&mut g, y_min);
        push_i16(&mut g, x_max);
        push_i16(&mut g, y_max);
        push_u16(&mut g, 3);
        push_u16(&mut g, 0);
        g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
        push_i16(&mut g, x_min);
        push_i16(&mut g, 0);
        push_i16(&mut g, x_max - x_min);
        push_i16(&mut g, 0);
        push_i16(&mut g, y_min);
        push_i16(&mut g, y_max - y_min);
        push_i16(&mut g, 0);
        push_i16(&mut g, -(y_max - y_min));
        while g.len() % 4 != 0 {
            g.push(0);
        }
        g
    }
    let glyphs = vec![
        rect_glyph(50, 0, 450, 700),
        rect_glyph(60, 0, 540, 720),
        rect_glyph(60, 0, 460, 520),
    ];
    let num_glyphs = glyphs.len() as u16;
    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    for g in &glyphs {
        push_u32(&mut loca, glyf.len() as u32);
        glyf.extend_from_slice(g);
    }
    push_u32(&mut loca, glyf.len() as u32);
    let mut head = Vec::new();
    push_u32(&mut head, 0x0001_0000);
    push_u32(&mut head, 0x0001_0000);
    push_u32(&mut head, 0);
    push_u32(&mut head, 0x5F0F_3CF5);
    push_u16(&mut head, 0x000B);
    push_u16(&mut head, 1000);
    head.extend_from_slice(&[0u8; 16]);
    push_i16(&mut head, 0);
    push_i16(&mut head, -200);
    push_i16(&mut head, 600);
    push_i16(&mut head, 800);
    push_u16(&mut head, 0);
    push_u16(&mut head, 8);
    push_i16(&mut head, 2);
    push_i16(&mut head, 1);
    push_i16(&mut head, 0);
    let mut hhea = Vec::new();
    push_u32(&mut hhea, 0x0001_0000);
    push_i16(&mut hhea, 800);
    push_i16(&mut hhea, -200);
    push_i16(&mut hhea, 0);
    push_u16(&mut hhea, 620);
    push_i16(&mut hhea, 0);
    push_i16(&mut hhea, 0);
    push_i16(&mut hhea, 540);
    push_i16(&mut hhea, 1);
    push_i16(&mut hhea, 0);
    push_i16(&mut hhea, 0);
    hhea.extend_from_slice(&[0u8; 8]);
    push_i16(&mut hhea, 0);
    push_u16(&mut hhea, num_glyphs);
    let mut maxp = Vec::new();
    push_u32(&mut maxp, 0x0001_0000);
    push_u16(&mut maxp, num_glyphs);
    maxp.extend_from_slice(&[0u8; 26]);
    let mut hmtx = Vec::new();
    for _ in 0..num_glyphs {
        push_u16(&mut hmtx, 620);
        push_i16(&mut hmtx, 50);
    }
    let pairs: &[(u16, u16)] = &[(b'A' as u16, 1), (b'a' as u16, 2)];
    let seg_count = (pairs.len() + 1) as u16;
    let mut fmt4 = Vec::new();
    push_u16(&mut fmt4, 4);
    push_u16(&mut fmt4, 16 + seg_count * 8);
    push_u16(&mut fmt4, 0);
    push_u16(&mut fmt4, seg_count * 2);
    push_u16(&mut fmt4, 4);
    push_u16(&mut fmt4, 1);
    push_u16(&mut fmt4, seg_count * 2 - 4);
    for &(ch, _) in pairs {
        push_u16(&mut fmt4, ch);
    }
    push_u16(&mut fmt4, 0xFFFF);
    push_u16(&mut fmt4, 0);
    for &(ch, _) in pairs {
        push_u16(&mut fmt4, ch);
    }
    push_u16(&mut fmt4, 0xFFFF);
    for &(ch, gid) in pairs {
        push_i16(&mut fmt4, gid.wrapping_sub(ch) as i16);
    }
    push_i16(&mut fmt4, 1);
    for _ in 0..seg_count {
        push_u16(&mut fmt4, 0);
    }
    let mut cmap = Vec::new();
    push_u16(&mut cmap, 0);
    push_u16(&mut cmap, 1);
    push_u16(&mut cmap, 3);
    push_u16(&mut cmap, 1);
    push_u32(&mut cmap, 12);
    cmap.extend_from_slice(&fmt4);
    let mut strings = Vec::new();
    let mut recs = Vec::new();
    for (nid, s) in [(1u16, family), (2u16, subfamily)] {
        let off = strings.len() as u16;
        let utf16: Vec<u8> = s.encode_utf16().flat_map(u16::to_be_bytes).collect();
        recs.push((nid, utf16.len() as u16, off));
        strings.extend_from_slice(&utf16);
    }
    let mut name_tbl = Vec::new();
    push_u16(&mut name_tbl, 0);
    push_u16(&mut name_tbl, recs.len() as u16);
    push_u16(&mut name_tbl, 6 + recs.len() as u16 * 12);
    for (nid, len, off) in recs {
        push_u16(&mut name_tbl, 3);
        push_u16(&mut name_tbl, 1);
        push_u16(&mut name_tbl, 0x0409);
        push_u16(&mut name_tbl, nid);
        push_u16(&mut name_tbl, len);
        push_u16(&mut name_tbl, off);
    }
    name_tbl.extend_from_slice(&strings);
    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name_tbl),
    ];
    tables.sort_by_key(|(t, _)| *t);
    let mut out = Vec::new();
    push_u32(&mut out, 0x0001_0000);
    push_u16(&mut out, tables.len() as u16);
    push_u16(&mut out, 128);
    push_u16(&mut out, 3);
    push_u16(&mut out, tables.len() as u16 * 16 - 128);
    let mut offset = 12 + tables.len() * 16;
    let mut padded = Vec::new();
    for (tag, mut data) in tables {
        let len = data.len() as u32;
        while data.len() % 4 != 0 {
            data.push(0);
        }
        let csum = data
            .as_chunks::<4>()
            .0
            .iter()
            .fold(0u32, |a, c| a.wrapping_add(u32::from_be_bytes(*c)));
        out.extend_from_slice(&tag);
        push_u32(&mut out, csum);
        push_u32(&mut out, offset as u32);
        push_u32(&mut out, len);
        offset += data.len();
        padded.push(data);
    }
    for p in padded {
        out.extend_from_slice(&p);
    }
    out
}

#[tokio::test]
async fn font_specimen_thumbnail_renders_caches_and_isolates_locked_folders() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pub_info = dir.path().join("uploads").join("PUBFONT0001.info");
    let sec_info = dir.path().join("uploads").join("SECFONT0001.info");
    let child_sec_info = dir.path().join("uploads").join("SECCHILDFNT1.info");
    fs::create_dir_all(&pub_info).expect("pub dir");
    fs::create_dir_all(&sec_info).expect("sec dir");
    fs::create_dir_all(&child_sec_info).expect("child sec dir");
    let ttf = minimal_test_ttf_bytes("Suzaku Grotesk", "Regular");
    fs::write(pub_info.join("grotesk.ttf"), &ttf).expect("write pub font");
    fs::write(sec_info.join("vault.ttf"), &ttf).expect("write sec font");
    fs::write(child_sec_info.join("nested.ttf"), &ttf).expect("write nested sec font");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    sql(
        &state,
        "INSERT INTO folders (id, eagle_id, name, eagle_extra_json) \
         VALUES (1, 'F000000000001', 'Vault', '{\"password\":\"vault-font-pass\"}');",
    );
    sql(
        &state,
        "INSERT INTO folders (id, parent_id, eagle_id, name) \
         VALUES (2, 1, 'F000000000002', 'Vault Fonts');",
    );
    seed_item(&state, 1, "PUBFONT0001", "grotesk", "ttf", &[], &[]);
    seed_item(
        &state,
        2,
        "SECFONT0001",
        "vault",
        "ttf",
        &[],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        3,
        "SECCHILDFNT1",
        "nested",
        "ttf",
        &[],
        &[FolderId(2)],
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let client = reqwest::Client::new();

    // 1. Unlocked font renders crisp WebP/PNG specimen thumbnail and populates render caches.
    let resp = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=PUBFONT0001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("pub font thumb");
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = header_text(&resp, "content-type");
    assert!(
        ct == "image/webp" || ct == "image/png",
        "unexpected mime {ct}"
    );
    let etag = header_text(&resp, "etag");
    assert!(!etag.is_empty());
    let body = resp.bytes().await.expect("body");
    let img = image::load_from_memory(&body).expect("valid specimen image");
    assert_eq!((img.width(), img.height()), (768, 576));
    assert_eq!(state.font_thumb_cache.lock().unwrap().len(), 1);

    // 2. If-None-Match hits 304 Not Modified without re-rendering.
    let not_mod = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=PUBFONT0001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .expect("304 font thumb");
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

    // 3. Locked-folder and descendant-folder fonts both return uniform 404 while locked.
    for path in [
        "/api/item/thumbnail?id=SECFONT0001",
        "/api/item/thumbnail?id=SECCHILDFNT1",
    ] {
        let locked = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("locked font thumb");
        assert_eq!(locked.status(), StatusCode::NOT_FOUND, "{path}");
    }

    // 4. Unlocking serves 200 with `Cache-Control: no-store` for both direct and descendant
    //    protected fonts and NEVER touches font_thumb_cache or DiskRenderCache.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "1", "password": "vault-font-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let disk_before: usize = fs::read_dir(dir.path().join("render_cache"))
        .map(|rd| rd.count())
        .unwrap_or(0);
    for path in [
        "/api/item/thumbnail?id=SECFONT0001",
        "/api/item/thumbnail?id=SECCHILDFNT1",
    ] {
        let unlocked = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("unlocked font thumb");
        assert_eq!(unlocked.status(), StatusCode::OK, "{path}");
        assert_eq!(
            header_text(&unlocked, "cache-control"),
            "no-store",
            "{path}"
        );
        let unlocked_body = unlocked.bytes().await.expect("unlocked body");
        assert!(image::load_from_memory(&unlocked_body).is_ok(), "{path}");
    }
    assert_eq!(
        state.font_thumb_cache.lock().unwrap().len(),
        1,
        "protected font specimens must not enter font_thumb_cache"
    );
    let disk_after: usize = fs::read_dir(dir.path().join("render_cache"))
        .map(|rd| rd.count())
        .unwrap_or(0);
    assert_eq!(
        disk_before, disk_after,
        "protected font specimens must not write to DiskRenderCache"
    );

    // 5. Re-locking blocks both direct and descendant fonts again immediately.
    let (st, _) = post_as(addr, "/api/folder/lock", LOCAL, json!({ "id": "1" })).await;
    assert_eq!(st, StatusCode::OK);
    for path in [
        "/api/item/thumbnail?id=SECFONT0001",
        "/api/item/thumbnail?id=SECCHILDFNT1",
    ] {
        let relocked = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("relocked font thumb");
        assert_eq!(relocked.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn smart_folder_api_supports_font_category_and_rejects_ambiguous_mixes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. Eagle `type equal font` condition translates cleanly with zero dropped rules.
    let (st, eagle_reply) = post_as(
        addr,
        "/api/smartFolder/create",
        LOCAL,
        json!({
            "name": "Eagle Fonts",
            "conditions": [{
                "match": "AND",
                "boolean": "TRUE",
                "rules": [{ "property": "type", "method": "equal", "value": "font" }]
            }]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{eagle_reply}");
    assert_eq!(eagle_reply["data"]["droppedRules"], json!([]));
    assert_eq!(eagle_reply["data"]["smartFolder"]["kinds"], json!([]));
    assert_eq!(
        eagle_reply["data"]["smartFolder"]["extensions"],
        json!(["ttf", "otf", "woff", "woff2", "ttc"])
    );

    // 2. Native preset with `kinds: ["font"]` normalizes cleanly to font extensions.
    let (st, native_reply) = post_as(
        addr,
        "/api/smartFolder/create",
        LOCAL,
        json!({
            "name": "All Fonts",
            "kinds": ["font"]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{native_reply}");
    assert_eq!(native_reply["data"]["smartFolder"]["kinds"], json!([]));
    assert_eq!(
        native_reply["data"]["smartFolder"]["extensions"],
        json!(["ttf", "otf", "woff", "woff2", "ttc"])
    );

    // 3. Mixing `font` with other media kinds or conflicting non-font extensions returns 400.
    let (st_mix, _) = post_as(
        addr,
        "/api/smartFolder/create",
        LOCAL,
        json!({
            "name": "Bad Mix",
            "kinds": ["image", "font"]
        }),
    )
    .await;
    assert_eq!(st_mix, StatusCode::BAD_REQUEST);

    let (st_conflict, _) = post_as(
        addr,
        "/api/smartFolder/create",
        LOCAL,
        json!({
            "name": "Bad Conflict",
            "kinds": ["font"],
            "extensions": ["png"]
        }),
    )
    .await;
    assert_eq!(st_conflict, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_resent_tag_edit_still_gets_its_reply_in_read_only_mode() {
    let dir = tempfile::tempdir().expect("dir");
    let state = trash_state()
        .with_mcp_settings(settings_file(dir.path(), r#"{ "read_only_mode": false }"#));
    let addr = spawn_router(build_router_with_options(
        state,
        RouterOptions {
            bearer_token: Some(LOCAL.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;
    let edit = |id: &str| json!({ "requestId": id, "ids": ["TRASH0000001"], "addTags": ["cat"], "source": "ai:test" });
    let (status, first) = post_as(addr, "/api/item/tags", LOCAL, edit("one")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    settings_file(dir.path(), r#"{ "read_only_mode": true }"#);
    let (status, again) = post_as(addr, "/api/item/tags", LOCAL, edit("one")).await;
    assert_eq!((status, &again), (StatusCode::OK, &first));
    let (status, _) = post_as(addr, "/api/item/tags", LOCAL, edit("two")).await;
    assert_eq!(status, StatusCode::LOCKED);
}

#[test]
fn under_lock_read_only_guard_refuses_change_sets_and_maps_to_423() {
    use phoenix_core::{ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, PhoenixError};

    let dir = tempfile::tempdir().expect("dir");
    let state = trash_state()
        .with_mcp_settings(settings_file(dir.path(), r#"{ "read_only_mode": false }"#));

    // Apply one change set while writable so we have an applied id to test undo against.
    let applied_id = ChangeSetId(901);
    let first = ChangeSet {
        id: applied_id,
        summary: "trash item 1".into(),
        actor: "test".into(),
        created_at_ms: 100,
        state: ChangeSetState::Proposed,
        ops: vec![ChangeOp::MoveToTrash { item_id: ItemId(1) }],
    };
    state
        .apply_change_set(first)
        .expect("initial apply succeeds while writable");
    assert!(trashed_at(&state, 1).is_some());

    // Turn Read-Only Mode on and call the under-lock paths directly (bypassing any outer HTTP
    // `require_writable` check) to prove the writer-lock guards themselves fail closed.
    settings_file(dir.path(), r#"{ "read_only_mode": true }"#);

    let second = ChangeSet {
        id: ChangeSetId(902),
        summary: "trash item 2".into(),
        actor: "test".into(),
        created_at_ms: 200,
        state: ChangeSetState::Proposed,
        ops: vec![ChangeOp::MoveToTrash { item_id: ItemId(2) }],
    };
    let apply_err = state
        .apply_change_set_guarded(second.clone(), |_, _| Ok(()))
        .expect_err("apply_change_set_guarded must refuse under writer lock");
    assert!(
        matches!(apply_err, PhoenixError::ReadOnly(_)),
        "expected ReadOnly, got {apply_err:?}"
    );
    assert_eq!(crate::api::storage(apply_err).status, StatusCode::LOCKED);
    assert_eq!(trashed_at(&state, 2), None);

    // HTTP comment/trash helper calling `apply_change_set` without an outer check maps to 423.
    let ops_err = crate::comment_api::apply_ops(
        &state,
        "test",
        "trash item 2".into(),
        vec![ChangeOp::MoveToTrash { item_id: ItemId(2) }],
    )
    .expect_err("apply_ops must map under-lock read-only to 423");
    assert_eq!(ops_err.status, StatusCode::LOCKED);
    assert_eq!(trashed_at(&state, 2), None);

    // Direct `undo_change_set` and session-scoped `undo_change_set_for_session` fail closed.
    let undo_err = state
        .undo_change_set(applied_id)
        .expect_err("undo_change_set must refuse under writer lock");
    assert!(
        matches!(undo_err, PhoenixError::ReadOnly(_)),
        "expected ReadOnly, got {undo_err:?}"
    );
    assert_eq!(crate::api::storage(undo_err).status, StatusCode::LOCKED);

    let session_undo_err = state
        .undo_change_set_for_session(applied_id, None, None)
        .expect_err("undo_change_set_for_session must refuse under writer lock");
    assert!(
        matches!(session_undo_err, PhoenixError::ReadOnly(_)),
        "expected ReadOnly, got {session_undo_err:?}"
    );
    assert_eq!(
        crate::api::storage(session_undo_err).status,
        StatusCode::LOCKED
    );
    assert!(trashed_at(&state, 1).is_some(), "item 1 must stay trashed");

    // RPC socket reports `read_only` (not `storage` / `internal`) for both apply and undo.
    for req in [
        phoenix_protocol::RpcRequest::ApplyChangeSet { change_set: second },
        phoenix_protocol::RpcRequest::UndoChangeSet { id: applied_id },
    ] {
        match state.handle_rpc(req) {
            phoenix_protocol::RpcResponse::Error { code, message } => {
                assert_eq!(code, "read_only", "{message}");
                assert!(message.contains("Read-Only Mode is on"), "{message}");
            }
            other => panic!("expected read_only RPC error, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn http_writes_blocked_on_writer_lock_return_423_when_read_only_turns_on() {
    let dir = tempfile::tempdir().expect("dir");
    let db_path = dir.path().join("toctou.db");
    let state = DaemonState::open(&db_path)
        .expect("open file-backed state")
        .with_mcp_settings(settings_file(dir.path(), r#"{ "read_only_mode": false }"#));
    seed_item(&state, 1, "TRASH0000001", "one", "jpg", &[], &[]);
    seed_item(&state, 2, "TRASH0000002", "two", "jpg", &[], &[]);
    seed_item(&state, 3, "TRASH0000003", "vid", "mp4", &[], &[]);

    let addr = spawn_router(build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(LOCAL.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;

    // Create a real change set while writable so `/api/changeset/undo` has a live id to undo.
    let (st, moved) = post_as(
        addr,
        "/api/item/moveToTrash",
        LOCAL,
        json!({ "itemIds": ["TRASH0000001"] }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{moved}");
    let change_set_id = moved["data"]["changeSetId"].as_u64().expect("changeSetId");

    // Hold the writer mutex on a background thread while Read-Only Mode is still OFF so each
    // handler passes its entry `require_writable` check and parks waiting for the writer lock.
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let hold_state = state.clone();
    let holder = std::thread::spawn(move || {
        let _guard = hold_state.lock_db().expect("hold writer lock");
        locked_tx.send(()).expect("signal lock acquired");
        let _ = release_rx.recv();
    });
    locked_rx.recv().expect("writer lock held");

    let comment_req = tokio::spawn(post_as(
        addr,
        "/api/item/comment/add",
        LOCAL,
        json!({ "itemId": "TRASH0000002", "annotation": "should not commit" }),
    ));
    let trash_req = tokio::spawn(post_as(
        addr,
        "/api/item/moveToTrash",
        LOCAL,
        json!({ "itemIds": ["TRASH0000002"] }),
    ));
    let undo_req = tokio::spawn(post_as(
        addr,
        "/api/changeset/undo",
        LOCAL,
        json!({ "changeSetId": change_set_id }),
    ));
    let funscript_req = tokio::spawn(post_as(
        addr,
        "/api/item/funscript",
        LOCAL,
        json!({ "id": "TRASH0000003", "offsetMs": 150 }),
    ));

    // Give handlers time to pass entry validation and queue on the writer mutex.
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    settings_file(dir.path(), r#"{ "read_only_mode": true }"#);
    release_tx.send(()).expect("release writer lock");
    holder.join().expect("join writer lock holder");

    for (name, handle) in [
        ("comment/add", comment_req),
        ("moveToTrash", trash_req),
        ("changeset/undo", undo_req),
        ("funscript", funscript_req),
    ] {
        let (status, body) = handle.await.expect("join handler");
        assert_eq!(status, StatusCode::LOCKED, "{name} must return 423: {body}");
    }

    assert_eq!(trashed_at(&state, 2), None, "item 2 must not be trashed");
    assert!(trashed_at(&state, 1).is_some(), "item 1 must stay trashed");
}

#[tokio::test]
async fn item_info_exposes_camera_exif_and_enforces_locked_folder_guard() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_LOCK"), "Locked", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"vault-secret\"}' WHERE id = 2;",
    );
    seed_item(
        &state,
        1,
        "EXIF0001",
        "portrait",
        "jpg",
        &[],
        &[FolderId(1)],
    );
    seed_item(&state, 2, "PLAIN002", "plain", "png", &[], &[FolderId(1)]);
    seed_item(&state, 3, "LOCK0003", "secret", "jpg", &[], &[FolderId(2)]);

    {
        let db = state.db.lock().expect("lock db");
        phoenix_db::exif::upsert_item_exif(
            db.conn(),
            &phoenix_db::exif::ItemExifRow {
                item_id: ItemId(1),
                file_mtime_ns: 12345,
                file_size: 4096,
                has_exif: true,
                camera_make: Some("SONY".into()),
                camera_model: Some("ILCE-7M4".into()),
                camera_label: Some("SONY ILCE-7M4".into()),
                lens_model: Some("FE 50mm F1.4 GM".into()),
                iso: Some(800),
                aperture: Some(2.8),
                focal_length_mm: Some(50.0),
                focal_length_35mm: Some(50),
                exposure_secs: Some(0.004),
                exposure_label: Some("1/250 s".into()),
                taken_at: Some("2026-06-15 14:23:10".into()),
                gps_lat: Some(35.6762),
                gps_lon: Some(139.6503),
                gps_alt_m: Some(42.0),
                gps_probed: true,
                indexed_at_ms: 1000,
            },
        )
        .expect("insert public exif");
        phoenix_db::exif::upsert_item_exif(
            db.conn(),
            &phoenix_db::exif::ItemExifRow {
                item_id: ItemId(3),
                file_mtime_ns: 12345,
                file_size: 4096,
                has_exif: true,
                camera_make: Some("Leica".into()),
                camera_model: Some("M11 Secret".into()),
                camera_label: Some("Leica M11 Secret".into()),
                lens_model: Some("Summilux 35mm".into()),
                iso: Some(200),
                aperture: Some(1.4),
                focal_length_mm: Some(35.0),
                focal_length_35mm: Some(35),
                exposure_secs: Some(0.002),
                exposure_label: Some("1/500 s".into()),
                taken_at: Some("2026-07-01 09:00:00".into()),
                gps_lat: Some(48.8566),
                gps_lon: Some(2.3522),
                gps_alt_m: Some(35.0),
                gps_probed: true,
                indexed_at_ms: 1000,
            },
        )
        .expect("insert locked exif");
    }

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. Unlocked EXIF item returns structured camera EXIF fields.
    let (st, info) = get_authed_json(addr, "/api/item/info?id=EXIF0001", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{info}");
    let exif = &info["data"]["exif"];
    assert_eq!(exif["make"], json!("SONY"));
    assert_eq!(exif["model"], json!("ILCE-7M4"));
    assert_eq!(exif["camera"], json!("SONY ILCE-7M4"));
    assert_eq!(exif["lensModel"], json!("FE 50mm F1.4 GM"));
    assert_eq!(exif["iso"], json!(800));
    assert_eq!(exif["aperture"], json!(2.8));
    assert_eq!(exif["apertureLabel"], json!("f/2.8"));
    assert_eq!(exif["focalLengthMm"], json!(50.0));
    assert_eq!(exif["focalLengthLabel"], json!("50 mm"));
    assert_eq!(exif["exposureSecs"], json!(0.004));
    assert_eq!(exif["exposureLabel"], json!("1/250 s"));
    assert_eq!(exif["takenAt"], json!("2026-06-15 14:23:10"));
    assert_eq!(exif["gpsLatitude"], json!(35.6762));
    assert_eq!(exif["gpsLongitude"], json!(139.6503));
    assert_eq!(exif["gpsAltitudeM"], json!(42.0));

    // 1b. DSL queries for has:gps, -has:gps, and bbox filter unlocked items accurately.
    let (st, has_gps) = get_authed_json(addr, "/api/item/list?dsl=has:gps", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{has_gps}");
    let gps_ids: Vec<&str> = has_gps["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect();
    assert_eq!(gps_ids, vec!["EXIF0001"]);

    let (st, no_gps) = get_authed_json(addr, "/api/item/list?dsl=-has:gps", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{no_gps}");
    let no_gps_ids: Vec<&str> = no_gps["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect();
    assert_eq!(no_gps_ids, vec!["PLAIN002"]);

    let (st, in_bbox) =
        get_authed_json(addr, "/api/item/list?dsl=bbox:35.0,139.0,36.0,140.0", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{in_bbox}");
    let bbox_ids: Vec<&str> = in_bbox["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect();
    assert_eq!(bbox_ids, vec!["EXIF0001"]);

    let (st, out_bbox) =
        get_authed_json(addr, "/api/item/list?dsl=bbox:48.0,2.0,49.0,3.0", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{out_bbox}");
    assert!(
        out_bbox["data"].as_array().unwrap().is_empty(),
        "locked Paris item must not leak via bbox query"
    );

    // 2. Non-EXIF item omits `exif`.
    let (st, plain_info) = get_authed_json(addr, "/api/item/info?id=PLAIN002", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{plain_info}");
    assert!(plain_info["data"].get("exif").is_none());

    // 3. Locked item returns uniform 404 and NEVER leaks EXIF metadata.
    let (st, locked_info) = get_authed_json(addr, "/api/item/info?id=LOCK0003", PHONE).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{locked_info}");
    let locked_text = locked_info.to_string();
    assert!(!locked_text.contains("Leica"));
    assert!(!locked_text.contains("Summilux"));

    // 4. Stale cached item_exif is bypassed when the original file on disk has changed (mtime/size).
    use image::ImageEncoder as _;
    let info_dir = dir.path().join("uploads").join("EXIF0001.info");
    std::fs::create_dir_all(&info_dir).expect("uploads info dir");
    let disk_jpg = info_dir.join("portrait.jpg");
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes());
    let make = b"Fujifilm\0";
    let model = b"X-T5\0";
    let make_off: u32 = 38;
    let model_off: u32 = make_off + make.len() as u32;
    let entry = |tag: u16, ty: u16, count: u32, val: u32| -> [u8; 12] {
        let mut e = [0u8; 12];
        e[0..2].copy_from_slice(&tag.to_le_bytes());
        e[2..4].copy_from_slice(&ty.to_le_bytes());
        e[4..8].copy_from_slice(&count.to_le_bytes());
        e[8..12].copy_from_slice(&val.to_le_bytes());
        e
    };
    tiff.extend_from_slice(&2u16.to_le_bytes());
    tiff.extend_from_slice(&entry(0x010F, 2, make.len() as u32, make_off));
    tiff.extend_from_slice(&entry(0x0110, 2, model.len() as u32, model_off));
    tiff.extend_from_slice(&0u32.to_le_bytes());
    tiff.extend_from_slice(make);
    tiff.extend_from_slice(model);
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
        .write_image(&[100u8; 4 * 4 * 3], 4, 4, image::ExtendedColorType::Rgb8)
        .expect("encode jpeg");
    let mut app1 = Vec::new();
    app1.extend_from_slice(&[0xFF, 0xE1]);
    app1.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&app1);
    out.extend_from_slice(&jpeg[2..]);
    std::fs::write(&disk_jpg, &out).expect("write updated jpeg");

    let (st, refreshed_info) = get_authed_json(addr, "/api/item/info?id=EXIF0001", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{refreshed_info}");
    assert_eq!(
        refreshed_info["data"]["exif"]["camera"],
        json!("Fujifilm X-T5"),
        "stale item_exif row must fall back to fresh disk EXIF when mtime/size changed"
    );
}

#[tokio::test]
async fn smart_folder_api_validates_persists_and_round_trips_native_exif_rules() {
    let state = DaemonState::open_in_memory().expect("open state");
    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. Create a native Smart Folder with full EXIF rules.
    let (st, created) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({
            "name": "Sony Fast Prime",
            "kinds": ["image"],
            "extra": {
                "exif": {
                    "camera_text": "SONY ILCE-7M4",
                    "lens_text": "50mm",
                    "iso": { "min": 100, "max": 1600 },
                    "aperture": { "min": 1.4, "max": 2.8 },
                    "focal_length_mm": { "min": 35.0, "max": 85.0 },
                    "exposure_secs": { "min": 0.0005, "max": 0.01 }
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    assert_eq!(created["data"]["droppedRules"], json!([]));
    let id = created["data"]["smartFolder"]["id"]
        .as_str()
        .expect("id")
        .to_string();
    let stored_exif = &created["data"]["smartFolder"]["extra"]["exif"];
    assert_eq!(stored_exif["camera_text"], json!("SONY ILCE-7M4"));
    assert_eq!(stored_exif["lens_text"], json!("50mm"));
    assert_eq!(stored_exif["iso"], json!({ "min": 100, "max": 1600 }));
    assert_eq!(stored_exif["aperture"], json!({ "min": 1.4, "max": 2.8 }));
    assert_eq!(
        stored_exif["focal_length_mm"],
        json!({ "min": 35.0, "max": 85.0 })
    );
    assert_eq!(
        stored_exif["exposure_secs"],
        json!({ "min": 0.0005, "max": 0.01 })
    );

    // 2. Rename-only update preserves `extra.exif`.
    let (st, renamed) = post_as(
        addr,
        "/api/smartFolder/update",
        PHONE,
        json!({ "id": id, "name": "Sony Primes" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{renamed}");
    assert_eq!(
        renamed["data"]["smartFolder"]["extra"]["exif"]["camera_text"],
        json!("SONY ILCE-7M4")
    );

    // 3. Empty `extra.exif` is omitted cleanly on round-trip.
    let (st, cleared) = post_as(
        addr,
        "/api/smartFolder/update",
        PHONE,
        json!({
            "id": id,
            "kinds": ["image"],
            "extra": {
                "exif": { "camera_text": "   ", "iso": { "min": null, "max": null } }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{cleared}");
    assert!(
        cleared["data"]["smartFolder"]["extra"]
            .get("exif")
            .is_none(),
        "empty exif should be omitted: {cleared}"
    );

    // 4. Invalid/malformed/out-of-bounds/inverted EXIF payloads fail with 400 Bad Request.
    for bad in [
        json!({ "name": "Bad type", "extra": { "exif": "Sony" } }),
        json!({ "name": "Unknown key", "extra": { "exif": { "flash": true } } }),
        json!({ "name": "Long cam", "extra": { "exif": { "camera_text": "a".repeat(1025) } } }),
        json!({ "name": "ISO inverted", "extra": { "exif": { "iso": { "min": 1600, "max": 400 } } } }),
        json!({ "name": "ISO min zero", "extra": { "exif": { "iso": { "min": 0 } } } }),
        json!({ "name": "ISO max zero", "extra": { "exif": { "iso": { "max": 0 } } } }),
        json!({ "name": "ISO negative", "extra": { "exif": { "iso": { "min": -10 } } } }),
        json!({ "name": "Aperture zero", "extra": { "exif": { "aperture": { "min": 0.0 } } } }),
        json!({ "name": "Aperture huge", "extra": { "exif": { "aperture": { "max": 5000.0 } } } }),
        json!({ "name": "Aperture inverted", "extra": { "exif": { "aperture": { "min": 5.6, "max": 2.8 } } } }),
        json!({ "name": "Focal zero", "extra": { "exif": { "focal_length_mm": { "min": 0.0 } } } }),
        json!({ "name": "Focal huge", "extra": { "exif": { "focal_length_mm": { "max": 200000.0 } } } }),
        json!({ "name": "Exposure zero", "extra": { "exif": { "exposure_secs": { "min": 0.0 } } } }),
        json!({ "name": "Exposure huge", "extra": { "exif": { "exposure_secs": { "max": 100000.0 } } } }),
        json!({ "name": "Exposure inverted", "extra": { "exif": { "exposure_secs": { "min": 1.0, "max": 0.1 } } } }),
    ] {
        let (status, reply) = post_as(addr, "/api/smartFolder/create", PHONE, bad.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {reply}");
    }
}

fn minimal_test_jpeg_bytes(width: u32, height: u32) -> Vec<u8> {
    use image::{ExtendedColorType, ImageEncoder as _, Rgb, RgbImage};
    let img = RgbImage::from_fn(width, height, |x, y| {
        Rgb([((x * 7) % 255) as u8, ((y * 5) % 255) as u8, 175])
    });
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 88)
        .write_image(img.as_raw(), width, height, ExtendedColorType::Rgb8)
        .expect("encode test jpeg");
    out
}

fn minimal_test_raf_bytes(width: u32, height: u32) -> Vec<u8> {
    let jpeg = minimal_test_jpeg_bytes(width, height);
    let mut buf = vec![0u8; 128];
    buf[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
    buf[84..88].copy_from_slice(&128u32.to_be_bytes());
    buf[88..92].copy_from_slice(&(jpeg.len() as u32).to_be_bytes());
    buf.extend_from_slice(&jpeg);
    buf
}

fn minimal_test_cr3_bytes(width: u32, height: u32) -> Vec<u8> {
    let jpeg = minimal_test_jpeg_bytes(width, height);
    let mk_box = |fourcc: &[u8; 4], payload: &[u8]| -> Vec<u8> {
        let mut b = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(fourcc);
        b.extend_from_slice(payload);
        b
    };
    let ftyp = mk_box(b"ftyp", b"crx \0\0\0\0crx isom");
    let mut prvw_payload = vec![0u8; 16];
    prvw_payload[6..8].copy_from_slice(&(width as u16).to_be_bytes());
    prvw_payload[8..10].copy_from_slice(&(height as u16).to_be_bytes());
    prvw_payload[12..16].copy_from_slice(&(jpeg.len() as u32).to_be_bytes());
    prvw_payload.extend_from_slice(&jpeg);
    let prvw = mk_box(b"PRVW", &prvw_payload);
    let mut uuid_payload = vec![
        0xEA, 0xF4, 0x2B, 0x5E, 0x1C, 0x98, 0x4B, 0x88, 0xB9, 0xFB, 0xB7, 0xDC, 0x40, 0x6E, 0x4D,
        0x16,
    ];
    // Real Canon CR3 files place an 8-byte header (flags+count) between CANON_CR3_PRVW_UUID and PRVW.
    uuid_payload.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
    uuid_payload.extend_from_slice(&prvw);
    let uuid = mk_box(b"uuid", &uuid_payload);
    let mut out = Vec::new();
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&uuid);
    out
}

fn minimal_test_dng_bytes(width: u32, height: u32, orientation: Option<u16>) -> Vec<u8> {
    let jpeg = minimal_test_jpeg_bytes(width, height);
    let entry = |tag: u16, ty: u16, count: u32, val: u32| -> [u8; 12] {
        let mut e = [0u8; 12];
        e[0..2].copy_from_slice(&tag.to_le_bytes());
        e[2..4].copy_from_slice(&ty.to_le_bytes());
        e[4..8].copy_from_slice(&count.to_le_bytes());
        e[8..12].copy_from_slice(&val.to_le_bytes());
        e
    };
    let mut buf = Vec::new();
    buf.extend_from_slice(b"II");
    buf.extend_from_slice(&42u16.to_le_bytes());
    buf.extend_from_slice(&8u32.to_le_bytes());
    let num_entries: u16 = if orientation.is_some() { 3 } else { 2 };
    let jpeg_off = 8 + 2 + usize::from(num_entries) * 12 + 4;
    buf.extend_from_slice(&num_entries.to_le_bytes());
    if let Some(o) = orientation {
        buf.extend_from_slice(&entry(0x0112, 3, 1, u32::from(o)));
    }
    buf.extend_from_slice(&entry(0x0201, 4, 1, jpeg_off as u32));
    buf.extend_from_slice(&entry(0x0202, 4, 1, jpeg.len() as u32));
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&jpeg);
    buf
}

#[tokio::test]
async fn camera_raw_thumbnail_file_mime_and_locked_folder_isolation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pub_dng_dir = dir.path().join("uploads").join("PUBDNG00001.info");
    let pub_cr3_dir = dir.path().join("uploads").join("PUBCR300001.info");
    let sec_raf_dir = dir.path().join("uploads").join("SECRAF00001.info");
    let child_raf_dir = dir.path().join("uploads").join("SECCHILDRAF1.info");
    for d in [&pub_dng_dir, &pub_cr3_dir, &sec_raf_dir, &child_raf_dir] {
        fs::create_dir_all(d).expect("mkdir");
    }
    fs::write(
        pub_dng_dir.join("studio.dng"),
        minimal_test_dng_bytes(80, 60, None),
    )
    .expect("write dng");
    fs::write(
        pub_cr3_dir.join("canon.cr3"),
        minimal_test_cr3_bytes(96, 64),
    )
    .expect("write cr3");
    let raf = minimal_test_raf_bytes(72, 48);
    fs::write(sec_raf_dir.join("vault.raf"), &raf).expect("write sec raf");
    fs::write(child_raf_dir.join("nested.raf"), &raf).expect("write nested sec raf");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    sql(
        &state,
        "INSERT INTO folders (id, eagle_id, name, eagle_extra_json) \
         VALUES (1, 'F000000000001', 'Vault', '{\"password\":\"vault-raw-pass\"}');",
    );
    sql(
        &state,
        "INSERT INTO folders (id, parent_id, eagle_id, name) \
         VALUES (2, 1, 'F000000000002', 'Vault RAWs');",
    );
    seed_item(&state, 1, "PUBDNG00001", "studio", "dng", &[], &[]);
    seed_item(&state, 2, "PUBCR300001", "canon", "cr3", &[], &[]);
    seed_item(
        &state,
        3,
        "SECRAF00001",
        "vault",
        "raf",
        &[],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        4,
        "SECCHILDRAF1",
        "nested",
        "raf",
        &[],
        &[FolderId(2)],
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let client = reqwest::Client::new();

    // 1. Unlocked DNG renders on-demand JPEG thumbnail, caches it, and validates 304 ETag.
    let resp = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=PUBDNG00001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("pub dng thumb");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_text(&resp, "content-type"), "image/jpeg");
    let etag = header_text(&resp, "etag");
    assert!(!etag.is_empty());
    let img = image::load_from_memory(&resp.bytes().await.expect("body")).expect("valid jpeg");
    assert_eq!((img.width(), img.height()), (80, 60));
    assert_eq!(state.raw_thumb_cache.lock().unwrap().len(), 1);

    let not_mod = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=PUBDNG00001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .expect("304 dng thumb");
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

    // 2. Original file endpoint serves exact RAW MIME types (not `image/tiff` or `video/mp4`).
    let dng_file = client
        .get(rpc_url(addr, "/api/item/original?id=PUBDNG00001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("dng file");
    assert_eq!(dng_file.status(), StatusCode::OK);
    assert_eq!(header_text(&dng_file, "content-type"), "image/x-adobe-dng");

    let cr3_file = client
        .get(rpc_url(addr, "/api/item/original?id=PUBCR300001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("cr3 file");
    assert_eq!(cr3_file.status(), StatusCode::OK);
    assert_eq!(header_text(&cr3_file, "content-type"), "image/x-canon-cr3");

    // 3. Locked-folder and descendant-folder RAW items return uniform 404 while locked.
    for path in [
        "/api/item/thumbnail?id=SECRAF00001",
        "/api/item/thumbnail?id=SECCHILDRAF1",
        "/api/item/original?id=SECRAF00001",
    ] {
        let locked = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("locked raw");
        assert_eq!(locked.status(), StatusCode::NOT_FOUND, "{path}");
    }

    // 4. Unlocking serves 200 with `Cache-Control: no-store` and NEVER touches raw_thumb_cache
    //    or DiskRenderCache.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "1", "password": "vault-raw-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let disk_before: usize = fs::read_dir(dir.path().join("render_cache"))
        .map(|rd| rd.count())
        .unwrap_or(0);
    for path in [
        "/api/item/thumbnail?id=SECRAF00001",
        "/api/item/thumbnail?id=SECCHILDRAF1",
    ] {
        let unlocked = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("unlocked raw thumb");
        assert_eq!(unlocked.status(), StatusCode::OK, "{path}");
        assert_eq!(
            header_text(&unlocked, "cache-control"),
            "no-store",
            "{path}"
        );
        let img = image::load_from_memory(&unlocked.bytes().await.expect("body"))
            .expect("valid unlocked raw thumb");
        assert_eq!((img.width(), img.height()), (72, 48));
    }
    assert_eq!(
        state.raw_thumb_cache.lock().unwrap().len(),
        1,
        "protected RAW thumbnails must not enter raw_thumb_cache"
    );
    let disk_after: usize = fs::read_dir(dir.path().join("render_cache"))
        .map(|rd| rd.count())
        .unwrap_or(0);
    assert_eq!(
        disk_before, disk_after,
        "protected RAW thumbnails must not write to DiskRenderCache"
    );

    // 5. Re-locking blocks both direct and descendant RAW items again immediately.
    let (st, _) = post_as(addr, "/api/folder/lock", LOCAL, json!({ "id": "1" })).await;
    assert_eq!(st, StatusCode::OK);
    for path in [
        "/api/item/thumbnail?id=SECRAF00001",
        "/api/item/thumbnail?id=SECCHILDRAF1",
    ] {
        let relocked = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("relocked raw thumb");
        assert_eq!(relocked.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn camera_raw_image_edit_copy_renders_with_single_pass_orientation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dng_dir = dir.path().join("uploads").join("EDITDNG0001.info");
    fs::create_dir_all(&dng_dir).expect("mkdir");
    // Landscape 80x40 preview with EXIF Orientation=6 (90 deg CW -> upright 40x80).
    fs::write(
        dng_dir.join("portrait.dng"),
        minimal_test_dng_bytes(80, 40, Some(6)),
    )
    .expect("write dng");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    seed_item(&state, 1, "EDITDNG0001", "portrait", "dng", &[], &[]);

    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let (status, reply) = post_as(
        addr,
        "/api/item/image-edit",
        LOCAL,
        json!({
            "id": "EDITDNG0001",
            "copy": true,
            "imageEdit": {
                "turns": 1,
                "flip_h": false
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let copy_id = reply["data"]["id"]
        .as_str()
        .expect("edited copy id")
        .to_string();
    assert_eq!(reply["data"]["ext"], json!("jpg"));
    // Upright 40x80 rotated by 1 turn (90 deg CW) -> 80x40 (never double-rotated).
    assert_eq!(reply["data"]["width"], json!(80));
    assert_eq!(reply["data"]["height"], json!(40));

    let client = reqwest::Client::new();
    let copy_resp = client
        .get(rpc_url(addr, &format!("/api/item/original?id={copy_id}")))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("fetch edited copy");
    assert_eq!(copy_resp.status(), StatusCode::OK);
    assert_eq!(header_text(&copy_resp, "content-type"), "image/jpeg");
    let decoded =
        image::load_from_memory(&copy_resp.bytes().await.expect("bytes")).expect("valid jpeg copy");
    assert_eq!((decoded.width(), decoded.height()), (80, 40));
}

#[tokio::test]
async fn model3d_thumbnail_renders_caches_and_isolates_locked_folders() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pub_info = dir.path().join("uploads").join("PUBM3D00001.info");
    let sec_info = dir.path().join("uploads").join("SECM3D00001.info");
    let child_sec_info = dir.path().join("uploads").join("SECCHLDM3D1.info");
    fs::create_dir_all(&pub_info).expect("pub dir");
    fs::create_dir_all(&sec_info).expect("sec dir");
    fs::create_dir_all(&child_sec_info).expect("child sec dir");

    let obj =
        b"v -1 -1 -1\nv 1 -1 -1\nv 1 1 -1\nv -1 1 -1\nv -1 -1 1\nv 1 -1 1\nv 1 1 1\nv -1 1 1\n\
f 1 2 3 4\nf 5 6 7 8\nf 1 2 6 5\nf 2 6 7 3\nf 4 3 7 8\nf 1 5 8 4\n";
    fs::write(pub_info.join("cube.obj"), obj).expect("write pub obj");
    fs::write(sec_info.join("vault.obj"), obj).expect("write sec obj");
    fs::write(child_sec_info.join("nested.obj"), obj).expect("write nested sec obj");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    sql(
        &state,
        "INSERT INTO folders (id, eagle_id, name, eagle_extra_json) \
         VALUES (1, 'F000000000001', 'Vault', '{\"password\":\"vault-3d-pass\"}');",
    );
    sql(
        &state,
        "INSERT INTO folders (id, parent_id, eagle_id, name) \
         VALUES (2, 1, 'F000000000002', 'Vault 3D');",
    );
    seed_item(&state, 1, "PUBM3D00001", "cube", "obj", &[], &[]);
    seed_item(
        &state,
        2,
        "SECM3D00001",
        "vault",
        "obj",
        &[],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        3,
        "SECCHLDM3D1",
        "nested",
        "obj",
        &[],
        &[FolderId(2)],
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let client = reqwest::Client::new();

    // 1. Unlocked 3D model renders crisp 768x576 WebP/PNG preview and populates render caches.
    let resp = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=PUBM3D00001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .send()
        .await
        .expect("pub 3d thumb");
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = header_text(&resp, "content-type");
    assert!(
        ct == "image/webp" || ct == "image/png",
        "unexpected mime {ct}"
    );
    let etag = header_text(&resp, "etag");
    assert!(!etag.is_empty());
    let body = resp.bytes().await.expect("body");
    let img = image::load_from_memory(&body).expect("valid 3d preview image");
    assert_eq!((img.width(), img.height()), (768, 576));
    assert_eq!(state.model3d_thumb_cache.lock().unwrap().len(), 1);

    // 2. If-None-Match hits 304 Not Modified without re-rendering.
    let not_mod = client
        .get(rpc_url(addr, "/api/item/thumbnail?id=PUBM3D00001"))
        .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .expect("304 3d thumb");
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

    // 3. Locked-folder and descendant-folder 3D models both return uniform 404 while locked.
    for path in [
        "/api/item/thumbnail?id=SECM3D00001",
        "/api/item/thumbnail?id=SECCHLDM3D1",
    ] {
        let locked = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("locked 3d thumb");
        assert_eq!(locked.status(), StatusCode::NOT_FOUND, "{path}");
    }

    // 4. Unlocking serves 200 with `Cache-Control: no-store` and NEVER touches caches.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "1", "password": "vault-3d-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let disk_before: usize = fs::read_dir(dir.path().join("render_cache"))
        .map(|rd| rd.count())
        .unwrap_or(0);
    for path in [
        "/api/item/thumbnail?id=SECM3D00001",
        "/api/item/thumbnail?id=SECCHLDM3D1",
    ] {
        let unlocked = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("unlocked 3d thumb");
        assert_eq!(unlocked.status(), StatusCode::OK, "{path}");
        assert_eq!(
            header_text(&unlocked, "cache-control"),
            "no-store",
            "{path}"
        );
        let unlocked_body = unlocked.bytes().await.expect("unlocked body");
        assert!(image::load_from_memory(&unlocked_body).is_ok(), "{path}");
    }
    assert_eq!(
        state.model3d_thumb_cache.lock().unwrap().len(),
        1,
        "protected 3D previews must not enter model3d_thumb_cache"
    );
    let disk_after: usize = fs::read_dir(dir.path().join("render_cache"))
        .map(|rd| rd.count())
        .unwrap_or(0);
    assert_eq!(
        disk_before, disk_after,
        "protected 3D previews must not write to DiskRenderCache"
    );

    // 5. Re-locking blocks both direct and descendant 3D models again immediately.
    let (st, _) = post_as(addr, "/api/folder/lock", LOCAL, json!({ "id": "1" })).await;
    assert_eq!(st, StatusCode::OK);
    for path in [
        "/api/item/thumbnail?id=SECM3D00001",
        "/api/item/thumbnail?id=SECCHLDM3D1",
    ] {
        let relocked = client
            .get(rpc_url(addr, path))
            .header(header::AUTHORIZATION, format!("Bearer {LOCAL}"))
            .send()
            .await
            .expect("relocked 3d thumb");
        assert_eq!(relocked.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn item_list_keyword_search_matches_ocr_text_for_short_and_long_queries() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_item(&state, 1, "OCR000000001", "scan_01", "png", &[], &[]);
    seed_item(&state, 2, "OCR000000002", "scan_02", "jpg", &[], &[]);
    {
        let db = state.db.lock().expect("lock db");
        let row1 = phoenix_db::ocr::ItemOcrRow::from_extracted(
            phoenix_core::ItemId(1),
            100,
            200,
            "Invoice #4092 Tokyo Station AI",
            "test-ocr",
            1_000,
        );
        let row2 = phoenix_db::ocr::ItemOcrRow::empty_probe(
            phoenix_core::ItemId(2),
            100,
            200,
            "test-ocr",
            1_000,
        );
        phoenix_db::ocr::upsert_item_ocr(db.conn(), &row1).expect("upsert row1");
        phoenix_db::ocr::upsert_item_ocr(db.conn(), &row2).expect("upsert row2");
    }

    let addr = spawn_daemon_with(state).await;

    // >= 3 chars (trigram FTS5 path)
    let (status, body) = get_json(addr, "/api/item/list?keyword=Invoice").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["data"].as_array().expect("data array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "OCR000000001");

    // < 3 chars (LIKE path)
    let (status, body) = get_json(addr, "/api/item/list?keyword=AI").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["data"].as_array().expect("data array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "OCR000000001");
}

#[tokio::test]
async fn edited_copy_of_vault_photo_inherits_vault_folder_and_stays_hidden_after_relock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let info_dir = dir.path().join("uploads").join("VLTEDIT0001.info");
    fs::create_dir_all(&info_dir).expect("mkdir");
    let img = image::RgbaImage::from_pixel(16, 12, image::Rgba([200, 40, 80, 255]));
    img.save(info_dir.join("secret.png")).expect("save png");

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    seed_folder(&state, 10, Some("F_VAULT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"vault-pass\"}' WHERE id = 10;",
    );
    seed_item(
        &state,
        1,
        "VLTEDIT0001",
        "secret",
        "png",
        &[],
        &[FolderId(10)],
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // Locked session cannot save an edited copy.
    let (st, _) = post_as(
        addr,
        "/api/item/image-edit",
        PHONE,
        json!({
            "id": "VLTEDIT0001",
            "imageEdit": { "turns": 1, "flip_h": false, "crop": null },
            "copy": true
        }),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Unlock vault, then save an edited copy.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "F_VAULT", "password": "vault-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, copy_body) = post_as(
        addr,
        "/api/item/image-edit",
        PHONE,
        json!({
            "id": "VLTEDIT0001",
            "imageEdit": { "turns": 1, "flip_h": false, "crop": null },
            "copy": true
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{copy_body}");
    let copy_id = copy_body["data"]["id"]
        .as_str()
        .expect("copy id")
        .to_string();
    assert_eq!(
        copy_body["data"]["folders"],
        json!(["F_VAULT"]),
        "edited copy must inherit the source vault folder"
    );

    // Re-lock vault: the edited copy must be completely hidden from item/list, delta, and original.
    let (st, _) = post_as(addr, "/api/folder/lock", PHONE, json!({ "id": "F_VAULT" })).await;
    assert_eq!(st, StatusCode::OK);

    let (st, list_body) = get_authed_json(addr, "/api/item/list", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        list_body["data"].as_array().unwrap().is_empty(),
        "relocked edited copy must not leak into public item/list: {list_body}"
    );
    let (st, _) = get_bytes_as(addr, &format!("/api/item/original?id={copy_id}"), PHONE).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn vault_originals_send_cache_control_no_store_and_uniform_404_when_locked() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (eid, fname) in [("PUBORIG0001", "pub.png"), ("VLTORIG0002", "sec.png")] {
        let d = dir.path().join("uploads").join(format!("{eid}.info"));
        fs::create_dir_all(&d).expect("mkdir");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255]))
            .save(d.join(fname))
            .expect("save");
    }
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"orig-pass\"}' WHERE id = 2;",
    );
    seed_item(&state, 1, "PUBORIG0001", "pub", "png", &[], &[FolderId(1)]);
    seed_item(&state, 2, "VLTORIG0002", "sec", "png", &[], &[FolderId(2)]);

    let addr = spawn_router(lan_router(state, None)).await;
    let client = reqwest::Client::new();

    // Locked vault item returns uniform 404 (indistinguishable from missing item ID).
    let locked_resp = client
        .get(rpc_url(addr, "/api/item/original?id=VLTORIG0002"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("locked orig");
    let missing_resp = client
        .get(rpc_url(addr, "/api/item/original?id=NO_SUCH_ITEM"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("missing orig");
    assert_eq!(locked_resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

    // Public original is private-cacheable.
    let pub_resp = client
        .get(rpc_url(addr, "/api/item/original?id=PUBORIG0001"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("pub orig");
    assert_eq!(pub_resp.status(), StatusCode::OK);
    assert_eq!(
        header_text(&pub_resp, "cache-control"),
        "private, max-age=3600"
    );

    // Unlock vault -> vault original serves 200 with Cache-Control: no-store.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "F_VLT", "password": "orig-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let vlt_resp = client
        .get(rpc_url(addr, "/api/item/original?id=VLTORIG0002"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("unlocked orig");
    assert_eq!(vlt_resp.status(), StatusCode::OK);
    assert_eq!(header_text(&vlt_resp, "cache-control"), "no-store");
}

#[tokio::test]
async fn sync_delta_since_zero_never_emits_vault_ids_in_deleted_ids() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"delta-pass\"}' WHERE id = 2;",
    );
    seed_item(&state, 1, "PUBDEL00001", "pub", "png", &[], &[FolderId(1)]);
    seed_item(&state, 2, "VLTDEL00002", "sec1", "png", &[], &[FolderId(2)]);
    seed_item(&state, 3, "VLTDEL00003", "sec2", "png", &[], &[FolderId(2)]);
    sql(&state, "UPDATE items SET modified_at_ms = 500;");

    let addr = spawn_router(lan_router(state, None)).await;

    let (st, delta) = get_authed_json(addr, "/api/sync/delta?since=0", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{delta}");
    assert_eq!(delta["data"]["deletedIds"], json!([]));
    let ids: Vec<&str> = delta["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["PUBDEL00001"]);
    // Next incremental poll at returned cursor also emits zero bogus tombstones.
    let next_since = delta["data"]["nextSince"].as_i64().unwrap();
    let next_after = delta["data"]["nextAfterId"].as_u64().unwrap();
    let (st, poll) = get_authed_json(
        addr,
        &format!("/api/sync/delta?since={next_since}&afterId={next_after}"),
        PHONE,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{poll}");
    assert_eq!(poll["data"]["deletedIds"], json!([]));
}

#[tokio::test]
async fn vault_totals_public_folder_covers_and_vault_only_tags_are_hidden_across_http_assistant_and_mcp()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl" }"#,
        ));
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"hide-pass\"}' WHERE id = 2;",
    );
    // Item 1: public only, tagged with `child_pub` (child of `parent_pub`) and `shared_tag`.
    // Item 2: filed in BOTH Public AND Vault (multi-homed), tagged with `vault_only_tag` and `shared_tag`.
    seed_item(
        &state,
        1,
        "PUBITEM0001",
        "pub",
        "png",
        &["parent_pub", "child_pub", "shared_tag"],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        2,
        "MULTI000002",
        "secret_multi",
        "png",
        &["vault_only_tag", "shared_tag"],
        &[FolderId(1), FolderId(2)],
    );
    // Set explicit parent-child tag relation (child_pub -> parent_pub) and make MULTI000002 the
    // stored cover of Public folder 1 to prove it gets replaced by PUBITEM0001 when Vault is locked.
    sql(
        &state,
        "UPDATE tags SET parent_id = (SELECT id FROM tags WHERE name = 'parent_pub')
             WHERE name = 'child_pub';
         UPDATE folders SET cover_item_id = 2 WHERE id = 1;",
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. `/api/library/info?mobile=1`: excludes locked item from totalItems, hides vault_only_tag,
    //    emits compact `tagParents` for visible tags, and excludes MULTI000002 from Public folder count & cover.
    let (st, info) = get_authed_json(addr, "/api/library/info?mobile=1", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{info}");
    assert_eq!(info["data"]["totalItems"], json!(1));
    assert_eq!(info["data"]["totalTags"], json!(3)); // parent_pub, child_pub, shared_tag (NOT vault_only_tag)
    assert_eq!(
        info["data"]["tagParents"],
        json!({ "child_pub": "parent_pub" })
    );
    let pub_folder = info["data"]["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "F_PUB")
        .expect("F_PUB");
    assert_eq!(pub_folder["itemCount"], json!(1));
    assert_eq!(pub_folder["coverItemId"], json!("PUBITEM0001"));

    // 2. `/api/folder/list`: excludes multi-homed vault item from Public folder count & cover.
    let (st, flist) = get_authed_json(addr, "/api/folder/list", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{flist}");
    let pub_flist = flist["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "F_PUB")
        .expect("F_PUB");
    assert_eq!(pub_flist["itemCount"], json!(1));
    assert_eq!(pub_flist["coverItemId"], json!("PUBITEM0001"));

    // 3. `/api/tag/list`: hides `vault_only_tag`.
    let (st, tlist) = get_authed_json(addr, "/api/tag/list", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{tlist}");
    let tag_names: Vec<&str> = tlist["data"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(!tag_names.contains(&"vault_only_tag"), "{tag_names:?}");
    assert!(tag_names.contains(&"shared_tag"));

    // 4. Assistant `stats`: excludes locked items, locked folder, and vault-only tag.
    let (st, chat) = post_as(
        addr,
        "/api/assistant/chat",
        PHONE,
        json!({ "message": "stats" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{chat}");
    assert_eq!(chat["data"]["stats"]["totalItems"], json!(1));
    assert_eq!(chat["data"]["stats"]["folders"], json!(1));
    assert_eq!(chat["data"]["stats"]["tags"], json!(3));

    // 5. MCP `suzaku_stats`, `suzaku_list_folders`, and `suzaku_list_tags`: strictly exclude locked vault.
    let stats_res = mcp(&state, "suzaku_stats", json!({}));
    assert!(stats_res.ok, "{stats_res:?}");
    assert_eq!(stats_res.payload["stats"]["total_items"], json!(1));
    assert_eq!(stats_res.payload["stats"]["total_folders"], json!(1));
    assert_eq!(stats_res.payload["stats"]["total_tags"], json!(3));

    let folders_res = mcp(&state, "suzaku_list_folders", json!({}));
    assert!(folders_res.ok, "{folders_res:?}");
    let mcp_pub = folders_res.payload["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "Public")
        .expect("Public");
    assert_eq!(mcp_pub["item_count"], json!(1));
    assert_eq!(mcp_pub["cover_item_id"], json!(1));

    let tags_res = mcp(&state, "suzaku_list_tags", json!({}));
    assert!(tags_res.ok, "{tags_res:?}");
    let mcp_tag_names: Vec<&str> = tags_res.payload["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        !mcp_tag_names.contains(&"vault_only_tag"),
        "{mcp_tag_names:?}"
    );
    assert!(mcp_tag_names.contains(&"shared_tag"));
}

#[tokio::test]
async fn upload_dedupe_treats_locked_vault_hash_as_new_upload() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"dedupe-pass\"}' WHERE id = 2;",
    );
    let mut png_bytes = Vec::new();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([90, 80, 70, 255]))
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode png");
    let hash = phoenix_media::hash::blake3_bytes(&png_bytes);
    seed_item(
        &state,
        1,
        "VLTDUP00001",
        "vault-pic",
        "png",
        &[],
        &[FolderId(2)],
    );
    {
        let db = state.db.lock().expect("lock db");
        db.conn()
            .execute(
                "UPDATE items SET blake3_hash = ?1 WHERE id = 1",
                [hash.as_slice()],
            )
            .expect("set hash");
    }

    let addr = spawn_router(lan_router(state, None)).await;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    let (st, reply) = post_as(
        addr,
        "/api/item/upload",
        PHONE,
        json!({ "filename": "fresh.png", "dataBase64": b64 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "must not return 403 oracle: {reply}");
    assert_eq!(reply["data"]["duplicate"], json!(false));
    assert_ne!(reply["data"]["id"], json!("VLTDUP00001"));
}

#[tokio::test]
async fn http_rejects_cross_site_fetch_and_sends_corp_same_origin() {
    let state = DaemonState::open_in_memory().expect("open state");
    let addr = spawn_router(build_router_with_options(state, RouterOptions::default())).await;
    let client = reqwest::Client::new();

    // Non-extension request with `Sec-Fetch-Site: cross-site` is rejected with 403 + CORP: same-origin.
    let cross = client
        .get(rpc_url(addr, "/health"))
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .expect("cross-site");
    assert_eq!(cross.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        header_text(&cross, "cross-origin-resource-policy"),
        "same-origin"
    );

    // Normal local request succeeds and emits `Cross-Origin-Resource-Policy: same-origin`.
    let local = client
        .get(rpc_url(addr, "/health"))
        .send()
        .await
        .expect("local");
    assert_eq!(local.status(), StatusCode::OK);
    assert_eq!(
        header_text(&local, "cross-origin-resource-policy"),
        "same-origin"
    );

    // Verified browser extension request on an allowlisted path still succeeds even if browser sends Sec-Fetch-Site: cross-site.
    let ext = client
        .get(rpc_url(addr, "/health"))
        .header(header::ORIGIN, "chrome-extension://abcdefghijklmnop")
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .expect("ext");
    assert_eq!(ext.status(), StatusCode::OK);
    assert_eq!(
        header_text(&ext, "access-control-allow-origin"),
        "chrome-extension://abcdefghijklmnop"
    );
}

#[tokio::test]
async fn read_only_mode_fails_closed_when_settings_file_is_corrupt() {
    let dir = tempfile::tempdir().expect("dir");
    let state = trash_state().with_mcp_settings(settings_file(dir.path(), "{not valid json"));
    let addr = spawn_daemon_with(state).await;

    let (_, info) = get_json(addr, "/api/library/info?mobile=1").await;
    assert_eq!(info["data"]["readOnlyMode"], json!(true), "{info}");

    let (st, reply) = post_json(
        addr,
        "/api/item/moveToTrash",
        json!({ "itemIds": ["TRASH0000001"] }),
    )
    .await;
    assert_eq!(st, StatusCode::LOCKED, "{reply}");
}

#[tokio::test]
async fn board_save_concurrency_rejects_stale_overwrite_with_409_and_current_updated_at() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    let addr = spawn_router(lan_router(state, None)).await;

    // 1. Create a board (no expectedUpdatedAtMs -> backwards compatible).
    let (st, created) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({
            "board": {
                "name": "Reference Board",
                "items": []
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    let board_id = created["data"]["board"]["id"]
        .as_str()
        .expect("board id")
        .to_string();
    let v1 = created["data"]["board"]["updated_at_ms"]
        .as_i64()
        .expect("v1 updated_at_ms");

    // 2. Matching expectedUpdatedAtMs succeeds and advances updated_at_ms.
    let (st, updated) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({
            "expectedUpdatedAtMs": v1,
            "board": {
                "id": board_id,
                "name": "Reference Board v2",
                "items": []
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{updated}");
    let v2 = updated["data"]["board"]["updated_at_ms"]
        .as_i64()
        .expect("v2 updated_at_ms");
    assert!(
        v2 > v1,
        "updatedAtMs must advance strictly: v1={v1}, v2={v2}"
    );

    // 3. Stale save using v1 (via baseUpdatedAtMs) fails with 409 Conflict carrying current v2!
    let (st, conflict) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({
            "baseUpdatedAtMs": v1,
            "board": {
                "id": board_id,
                "name": "Stale Overwrite",
                "items": []
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["updatedAtMs"], json!(v2));
    assert_eq!(conflict["data"]["updatedAtMs"], json!(v2));
    assert_eq!(conflict["data"]["conflict"], json!(true));

    // Confirm board name was NOT clobbered.
    let (st, list) = get_authed_json(addr, "/api/board/list", PHONE).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list["data"][0]["name"], json!("Reference Board v2"));

    // 4. Omitting expectedUpdatedAtMs still works (backwards compatible).
    let (st, compat) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({
            "board": {
                "id": board_id,
                "name": "Backwards Compat Save",
                "items": []
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{compat}");
    assert_eq!(
        compat["data"]["board"]["name"],
        json!("Backwards Compat Save")
    );
}

#[tokio::test]
async fn smart_folder_api_accepts_ocr_text_scope_kind_3d_and_kind_animated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    let addr = spawn_router(lan_router(state, None)).await;

    // 1. Native preset with `extra.scope.ocr_text: false` round-trips cleanly.
    let (st, created) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({
            "name": "No OCR Scope",
            "search_query": "invoice",
            "extra": {
                "scope": {
                    "name": true,
                    "tags": true,
                    "url": true,
                    "notes": true,
                    "ocr_text": false
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    assert_eq!(
        created["data"]["smartFolder"]["extra"]["scope"]["ocr_text"],
        json!(false)
    );

    // 2. Default scope (all defaults incl. ocr_text: true) normalizes away cleanly.
    let (st, default_scope) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({
            "name": "Default OCR Scope",
            "kinds": ["animated"],
            "extra": {
                "scope": {
                    "name": true,
                    "folder_name": false,
                    "folder_description": false,
                    "extension": false,
                    "tags": true,
                    "url": true,
                    "notes": true,
                    "ocr_text": true
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{default_scope}");
    assert_eq!(
        default_scope["data"]["smartFolder"]["kinds"],
        json!(["animated_image"])
    );
    assert!(
        default_scope["data"]["smartFolder"]["extra"]
            .get("scope")
            .is_none()
    );

    // 3. `kind: 3d` expands cleanly to MODEL_3D_EXTENSIONS.
    let (st, model_sf) = post_as(
        addr,
        "/api/smartFolder/create",
        PHONE,
        json!({
            "name": "3D Assets",
            "kinds": ["3d"]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{model_sf}");
    let exts: Vec<&str> = model_sf["data"]["smartFolder"]["extensions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(exts.contains(&"glb") && exts.contains(&"obj"), "{exts:?}");
}

#[tokio::test]
async fn item_info_exposes_ocr_text_and_ext_param_expands_jpg_jpeg_twins() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_item(&state, 1, "TWINJPG0001", "photo_a", "jpg", &[], &[]);
    seed_item(&state, 2, "TWINJPEG002", "photo_b", "jpeg", &[], &[]);
    seed_item(&state, 3, "TWINPNG0003", "photo_c", "png", &[], &[]);
    {
        let db = state.db.lock().expect("lock db");
        let row = phoenix_db::ocr::ItemOcrRow::from_extracted(
            phoenix_core::ItemId(1),
            100,
            200,
            "Extracted receipt text",
            "apple-vision",
            1_000,
        );
        phoenix_db::ocr::upsert_item_ocr(db.conn(), &row).expect("upsert ocr");
    }

    let addr = spawn_daemon_with(state).await;

    // GET /api/item/info exposes ocrText and ocrEngine when present, omits when absent.
    let (st, info1) = get_json(addr, "/api/item/info?id=TWINJPG0001").await;
    assert_eq!(st, StatusCode::OK, "{info1}");
    assert_eq!(info1["data"]["ocrText"], json!("Extracted receipt text"));
    assert_eq!(info1["data"]["ocrEngine"], json!("apple-vision"));

    let (st, info2) = get_json(addr, "/api/item/info?id=TWINJPEG002").await;
    assert_eq!(st, StatusCode::OK, "{info2}");
    assert!(info2["data"].get("ocrText").is_none());

    // ?ext=jpg matches both .jpg and .jpeg, and ?ext=jpeg matches both too.
    for query in ["/api/item/list?ext=jpg", "/api/item/list?ext=jpeg"] {
        let (st, list) = get_json(addr, query).await;
        assert_eq!(st, StatusCode::OK, "{list}");
        let mut ids: Vec<&str> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["id"].as_str())
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["TWINJPEG002", "TWINJPG0001"], "query={query}");
    }
}

#[tokio::test]
async fn item_original_remove_location_strips_gps_and_respects_vault_locks() {
    use image::ImageEncoder as _;

    let dir = tempfile::tempdir().expect("tempdir");
    // Build a JPEG with camera Make ("Canon") + GPS IFD (35°N, 139°E).
    let build_gps_jpeg = || -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        // IFD0: 2 entries -> Make (0x010F), GPSInfoIFDPointer (0x8825)
        tiff.extend_from_slice(&2u16.to_le_bytes());
        let make = b"Canon\0";
        let make_off: u32 = 8 + 2 + 2 * 12 + 4; // 38
        let gps_ifd_off: u32 = make_off + make.len() as u32; // 44
        let entry = |tag: u16, ty: u16, count: u32, val: u32| -> [u8; 12] {
            let mut e = [0u8; 12];
            e[0..2].copy_from_slice(&tag.to_le_bytes());
            e[2..4].copy_from_slice(&ty.to_le_bytes());
            e[4..8].copy_from_slice(&count.to_le_bytes());
            e[8..12].copy_from_slice(&val.to_le_bytes());
            e
        };
        tiff.extend_from_slice(&entry(0x010F, 2, make.len() as u32, make_off));
        tiff.extend_from_slice(&entry(0x8825, 4, 1, gps_ifd_off));
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(make);
        assert_eq!(tiff.len() as u32, gps_ifd_off);
        // GPS IFD: 4 entries -> LatRef 'N', Lat 35/1, LonRef 'E', Lon 139/1
        tiff.extend_from_slice(&4u16.to_le_bytes());
        let lat_off: u32 = gps_ifd_off + 2 + 4 * 12 + 4;
        let lon_off: u32 = lat_off + 24;
        tiff.extend_from_slice(&entry(0x0001, 2, 2, u32::from_le_bytes(*b"N\0\0\0")));
        tiff.extend_from_slice(&entry(0x0002, 5, 3, lat_off));
        tiff.extend_from_slice(&entry(0x0003, 2, 2, u32::from_le_bytes(*b"E\0\0\0")));
        tiff.extend_from_slice(&entry(0x0004, 5, 3, lon_off));
        tiff.extend_from_slice(&0u32.to_le_bytes());
        for deg in [35u32, 139u32] {
            for (num, den) in [(deg, 1u32), (0, 1), (0, 1)] {
                tiff.extend_from_slice(&num.to_le_bytes());
                tiff.extend_from_slice(&den.to_le_bytes());
            }
        }
        let rgb = image::RgbImage::from_pixel(8, 8, image::Rgb([120, 160, 200]));
        let mut out = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
        enc.set_exif_metadata(tiff).expect("set exif");
        enc.write_image(rgb.as_raw(), 8, 8, image::ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        out
    };

    let gps_jpg = build_gps_jpeg();
    for (eid, fname) in [("GPSPUB00001", "pub.jpg"), ("GPSVLT00002", "sec.jpg")] {
        let d = dir.path().join("uploads").join(format!("{eid}.info"));
        fs::create_dir_all(&d).expect("mkdir");
        fs::write(d.join(fname), &gps_jpg).expect("write jpg");
    }

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"gps-pass\"}' WHERE id = 2;",
    );
    seed_item(&state, 1, "GPSPUB00001", "pub", "jpg", &[], &[]);
    seed_item(&state, 2, "GPSVLT00002", "sec", "jpg", &[], &[FolderId(2)]);

    let addr = spawn_router(lan_router(state, None)).await;
    let client = reqwest::Client::new();

    // 1. Raw original still has GPS coordinates.
    let raw_bytes = client
        .get(rpc_url(addr, "/api/item/original?id=GPSPUB00001"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("raw")
        .bytes()
        .await
        .expect("bytes");
    let raw_file = dir.path().join("check_raw.jpg");
    fs::write(&raw_file, &raw_bytes).expect("write raw");
    let raw_exif = phoenix_media::exif_meta::read_camera_exif(&raw_file).expect("raw exif");
    assert!(raw_exif.gps_latitude.is_some());

    // 2. `?removeLocation=1` strips GPS while preserving camera Make.
    let stripped_resp = client
        .get(rpc_url(
            addr,
            "/api/item/original?id=GPSPUB00001&removeLocation=1",
        ))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("stripped");
    assert_eq!(stripped_resp.status(), StatusCode::OK);
    assert_eq!(header_text(&stripped_resp, "content-type"), "image/jpeg");
    let stripped_bytes = stripped_resp.bytes().await.expect("stripped bytes");
    let stripped_file = dir.path().join("check_stripped.jpg");
    fs::write(&stripped_file, &stripped_bytes).expect("write stripped");
    let stripped_exif =
        phoenix_media::exif_meta::read_camera_exif(&stripped_file).expect("stripped exif");
    assert_eq!(stripped_exif.make.as_deref(), Some("Canon"));
    assert!(
        stripped_exif.gps_latitude.is_none() && stripped_exif.gps_longitude.is_none(),
        "GPS must be stripped: {stripped_exif:?}"
    );

    // 3. Vault item with `?removeLocation=1` returns uniform 404 while locked, and 200 with
    //    `Cache-Control: no-store` once unlocked.
    let locked_resp = client
        .get(rpc_url(
            addr,
            "/api/item/original?id=GPSVLT00002&removeLocation=1",
        ))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("locked noloc");
    assert_eq!(locked_resp.status(), StatusCode::NOT_FOUND);

    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        PHONE,
        json!({ "id": "F_VLT", "password": "gps-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let unlocked_resp = client
        .get(rpc_url(
            addr,
            "/api/item/original?id=GPSVLT00002&removeLocation=1",
        ))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("unlocked noloc");
    assert_eq!(unlocked_resp.status(), StatusCode::OK);
    assert_eq!(header_text(&unlocked_resp, "cache-control"), "no-store");
}

#[tokio::test]
async fn clipper_allowlists_tag_list_and_check_urls_with_locked_isolation_and_mobile_tag_parent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_mcp_settings(settings_file(dir.path(), r#"{ "read_only_mode": false }"#));
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"clip-pass\"}' WHERE id = 2;",
    );
    seed_item(
        &state,
        1,
        "CLIPPUB0001",
        "Public Ref",
        "png",
        &["anime", "portrait"],
        &[FolderId(1)],
    );
    seed_item(
        &state,
        2,
        "CLIPVLT0002",
        "Secret Ref",
        "png",
        &["secret_tag"],
        &[FolderId(2)],
    );
    sql(
        &state,
        "UPDATE items SET url = 'https://example.com/public' WHERE id = 1;
         UPDATE items SET url = 'https://example.com/secret' WHERE id = 2;",
    );

    let router = build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(LOCAL.to_string()),
            extra_bearer_tokens: vec![PHONE.to_string()],
            allow_non_loopback_host: true,
            ..RouterOptions::default()
        },
    );
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();
    let ext_origin = "chrome-extension://clipperextensionid";

    // Even if LOCAL unlocks Vault, browser extensions ALWAYS enforce session_id = 0 isolation!
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "F_VLT", "password": "clip-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 1. Extension GET /api/tag/list succeeds with CORS and hides `secret_tag`.
    let tag_resp = client
        .get(rpc_url(addr, "/api/tag/list"))
        .header(header::ORIGIN, ext_origin)
        .send()
        .await
        .expect("ext tag list");
    assert_eq!(tag_resp.status(), StatusCode::OK);
    assert_eq!(
        header_text(&tag_resp, "access-control-allow-origin"),
        ext_origin
    );
    let tag_body: Value = tag_resp.json().await.expect("tag json");
    let tag_names: Vec<&str> = tag_body["data"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(tag_names.contains(&"anime") && tag_names.contains(&"portrait"));
    assert!(!tag_names.contains(&"secret_tag"), "{tag_names:?}");

    // 2. Extension POST /api/item/checkUrls succeeds with CORS, matches public URL, hides vault URL.
    let url_resp = client
        .post(rpc_url(addr, "/api/item/checkUrls"))
        .header(header::ORIGIN, ext_origin)
        .json(&json!({
            "urls": [
                "https://example.com/public",
                "https://example.com/secret",
                "https://example.com/missing"
            ]
        }))
        .send()
        .await
        .expect("ext checkUrls");
    assert_eq!(url_resp.status(), StatusCode::OK);
    assert_eq!(
        header_text(&url_resp, "access-control-allow-origin"),
        ext_origin
    );
    let url_body: Value = url_resp.json().await.expect("url json");
    assert_eq!(
        url_body["data"]["existing"],
        json!(["https://example.com/public"])
    );
    assert_eq!(
        url_body["data"]["matches"]["https://example.com/public"]["id"],
        json!("CLIPPUB0001")
    );
    assert!(
        url_body["data"]["matches"]
            .get("https://example.com/secret")
            .is_none()
    );

    // 3. Authenticated paired mobile can reparent visible tags via POST /api/tag/parent,
    //    cannot reparent hidden vault-only tags (404), and cannot create cycles (400).
    let (st, parent_ok) = post_as(
        addr,
        "/api/tag/parent",
        PHONE,
        json!({ "name": "portrait", "parentId": "anime" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{parent_ok}");
    assert!(parent_ok["data"]["tags"][0]["parentId"].is_u64());

    let (st, cycle_err) = post_as(
        addr,
        "/api/tag/parent",
        PHONE,
        json!({ "name": "anime", "parentId": "portrait" }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{cycle_err}");

    let (st, hidden_err) = post_as(
        addr,
        "/api/tag/parent",
        PHONE,
        json!({ "name": "portrait", "parentId": "secret_tag" }),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{hidden_err}");

    // Read-Only Mode blocks mobile POST /api/tag/parent with 423.
    settings_file(dir.path(), r#"{ "read_only_mode": true }"#);
    let (st, ro_err) = post_as(
        addr,
        "/api/tag/parent",
        PHONE,
        json!({ "name": "portrait", "parentId": null }),
    )
    .await;
    assert_eq!(st, StatusCode::LOCKED, "{ro_err}");
}

#[tokio::test]
async fn sync_delta_vault_evictions_cover_unflagged_pages_since1_new_vault_items_and_genuine_moves()
{
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    seed_folder(&state, 3, Some("F_SUB"), "Public Sub", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"evict-pass\"}' WHERE id = 2;",
    );
    seed_item(&state, 1, "EVPUB000001", "pub1", "png", &[], &[FolderId(1)]);
    seed_item(&state, 2, "EVPUB000002", "pub2", "png", &[], &[FolderId(3)]);
    seed_item(&state, 3, "EVVLT000003", "pre", "png", &[], &[FolderId(2)]);
    sql(
        &state,
        "UPDATE items SET modified_at_ms = 100 WHERE id = 1;
         UPDATE items SET modified_at_ms = 150 WHERE id = 2;
         UPDATE items SET modified_at_ms = 200 WHERE id = 3;",
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // (a) Unflagged multi-page initial sync (NO `fullSync=1`): page 1 and page 2 leak zero vault IDs.
    let (st, p1) = get_authed_json(addr, "/api/sync/delta?since=0&limit=1", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{p1}");
    assert_eq!(p1["data"]["items"][0]["id"], json!("EVPUB000001"));
    assert_eq!(p1["data"]["deletedIds"], json!([]));
    assert_eq!(p1["data"]["hasMore"], json!(true));
    let p1_since = p1["data"]["nextSince"].as_i64().unwrap();
    let p1_after = p1["data"]["nextAfterId"].as_u64().unwrap();

    let (st, p2) = get_authed_json(
        addr,
        &format!("/api/sync/delta?since={p1_since}&afterId={p1_after}&limit=1"),
        PHONE,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{p2}");
    assert_eq!(p2["data"]["items"][0]["id"], json!("EVPUB000002"));
    assert_eq!(p2["data"]["deletedIds"], json!([]));
    assert_eq!(p2["data"]["hasMore"], json!(false));
    let cursor_since = p2["data"]["nextSince"].as_i64().unwrap();
    let cursor_after = p2["data"]["nextAfterId"].as_u64().unwrap();

    // (b) `?since=1` probe without `checkTombstones` must NEVER leak vault IDs in `deletedIds`.
    let (st, probe) = get_authed_json(addr, "/api/sync/delta?since=1", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{probe}");
    assert_eq!(probe["data"]["deletedIds"], json!([]));
    assert!(!probe.to_string().contains("EVVLT000003"));

    // Pre-boot cursor (`since=1 < eviction_floor_ms=200`) with `checkTombstones=1` returns 410 Gone
    // without leaking any vault IDs.
    let (st, stale) =
        get_authed_json(addr, "/api/sync/delta?since=1&checkTombstones=1", PHONE).await;
    assert_eq!(st, StatusCode::GONE, "{stale}");
    assert!(!stale.to_string().contains("EVVLT000003"));

    // (c) Brand-new item created directly inside a locked folder MUST NOT appear in `deletedIds`.
    seed_item(
        &state,
        4,
        "EVNEWVLT004",
        "newvlt",
        "png",
        &[],
        &[FolderId(2)],
    );
    sql(
        &state,
        "UPDATE items SET modified_at_ms = 300 WHERE id = 4;",
    );
    let (st, after_new) = get_authed_json(
        addr,
        &format!("/api/sync/delta?since={cursor_since}&afterId={cursor_after}&checkTombstones=1"),
        PHONE,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{after_new}");
    assert_eq!(after_new["data"]["deletedIds"], json!([]));
    assert!(!after_new.to_string().contains("EVNEWVLT004"));

    // (d) Moving previously-public `EVPUB000001` into locked folder via HTTP (unlocked on LOCAL)
    //     MUST emit `EVPUB000001` in `deletedIds` for locked `PHONE`.
    let (st, _) = post_as(
        addr,
        "/api/folder/unlock",
        LOCAL,
        json!({ "id": "F_VLT", "password": "evict-pass" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, mv_item) = post_as(
        addr,
        "/api/item/update",
        LOCAL,
        json!({ "id": "EVPUB000001", "folders": ["F_VLT"] }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{mv_item}");

    let (st, ev1) = get_authed_json(
        addr,
        &format!("/api/sync/delta?since={cursor_since}&afterId={cursor_after}&checkTombstones=1"),
        PHONE,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ev1}");
    assert_eq!(ev1["data"]["deletedIds"], json!(["EVPUB000001"]));
    let c2_since = ev1["data"]["nextSince"].as_i64().unwrap();
    let c2_after = ev1["data"]["nextAfterId"].as_u64().unwrap();

    // Moving public folder `F_SUB` (containing `EVPUB000002`) under locked `F_VLT` MUST emit
    // `EVPUB000002` in `deletedIds` even though `EVPUB000002.modified_at_ms` did not change
    // and even if the DB's item timestamps are ahead of wall-clock `now_ms()`.
    let future_ts = c2_since.saturating_add(60_000);
    {
        let db = state.db.lock().unwrap();
        db.conn()
            .execute(
                "UPDATE items SET modified_at_ms = ?1 WHERE eagle_id = 'EVPUB000001'",
                rusqlite::params![future_ts],
            )
            .unwrap();
    }
    let (st, mv_folder) = post_as(
        addr,
        "/api/folder/move",
        LOCAL,
        json!({ "folderId": "F_SUB", "parent": "F_VLT" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{mv_folder}");
    let (st, ev2) = get_authed_json(
        addr,
        &format!("/api/sync/delta?since={future_ts}&afterId=0&checkTombstones=1"),
        PHONE,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ev2}");
    assert_eq!(ev2["data"]["deletedIds"], json!(["EVPUB000002"]));
    assert!(!ev2.to_string().contains("EVVLT000003"));
    assert!(!ev2.to_string().contains("EVNEWVLT004"));
    let _ = c2_after;
}

#[tokio::test]
async fn vault_parent_container_and_tag_groups_hide_vault_only_subtrees_across_http_and_mcp() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl" }"#,
        ));
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"subtree-pass\"}' WHERE id = 2;",
    );
    seed_item(&state, 1, "SUBPUB00001", "pub", "png", &[], &[FolderId(1)]);
    seed_item(&state, 2, "SUBVLT00002", "vlt", "png", &[], &[FolderId(2)]);
    sql(
        &state,
        "INSERT INTO tag_groups (id, name, color_hex) VALUES (1, 'SecretGroup', '#ff0000');
         INSERT INTO tag_groups (id, name, color_hex) VALUES (2, 'MixedGroup', '#00ff00');
         INSERT INTO tags (id, name, group_id, parent_id) VALUES
           (1, 'VaultParentSecret', 1, NULL),
           (2, 'VaultChild', 1, 1),
           (3, 'UnusedPublicTag', 2, NULL),
           (4, 'SharedParent', 2, NULL),
           (5, 'PublicChild', 2, 4),
           (6, 'LockedChild', 2, 4);
         INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES
           (2, 2, 0, 'user', 1000),
           (1, 5, 0, 'user', 1000),
           (2, 6, 0, 'user', 1000);",
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    // 1. GET /api/tag/list hides VaultParentSecret, VaultChild, LockedChild; keeps UnusedPublicTag,
    //    SharedParent, PublicChild.
    let (st, tag_list) = get_authed_json(addr, "/api/tag/list", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{tag_list}");
    let listed: Vec<&str> = tag_list["data"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for hidden in ["VaultParentSecret", "VaultChild", "LockedChild"] {
        assert!(
            !listed.contains(&hidden),
            "tag/list leaked {hidden}: {listed:?}"
        );
    }
    for visible in ["UnusedPublicTag", "SharedParent", "PublicChild"] {
        assert!(
            listed.contains(&visible),
            "tag/list dropped {visible}: {listed:?}"
        );
    }

    // 2. GET /api/library/info?mobile=1 hides them in `tags`, `tagParents`, and `tagsGroups`.
    let (st, info) = get_authed_json(addr, "/api/library/info?mobile=1", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{info}");
    let info_text = info.to_string();
    for hidden in ["VaultParentSecret", "VaultChild", "LockedChild"] {
        assert!(!info_text.contains(hidden), "library/info leaked {hidden}");
    }
    assert_eq!(
        info["data"]["tagParents"]["PublicChild"],
        json!("SharedParent")
    );

    // 3. GET /api/tag/groups filters vault-only tags and vault-only parent containers.
    let (st, groups) = get_authed_json(addr, "/api/tag/groups", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{groups}");
    let groups_text = groups.to_string();
    for hidden in ["VaultParentSecret", "VaultChild", "LockedChild"] {
        assert!(!groups_text.contains(hidden), "tag/groups leaked {hidden}");
    }
    let secret_group = groups["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["name"] == "SecretGroup")
        .expect("SecretGroup entry");
    assert_eq!(secret_group["tags"], json!([]));

    // 4. MCP `suzaku_list_tags` applies the exact same subtree rule.
    let mcp_tags = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_list_tags".into(),
            arguments: json!({}),
        },
    );
    assert!(mcp_tags.ok, "{mcp_tags:?}");
    let mcp_names: Vec<&str> = mcp_tags.payload["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for hidden in ["VaultParentSecret", "VaultChild", "LockedChild"] {
        assert!(
            !mcp_names.contains(&hidden),
            "mcp leaked {hidden}: {mcp_names:?}"
        );
    }
    for visible in ["UnusedPublicTag", "SharedParent", "PublicChild"] {
        assert!(
            mcp_names.contains(&visible),
            "mcp dropped {visible}: {mcp_names:?}"
        );
    }
}

#[tokio::test]
async fn mcp_tag_management_refuses_vault_only_and_locked_item_tags() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl" }"#,
        ));
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"mgmt-pass\"}' WHERE id = 2;",
    );
    seed_item(&state, 1, "MGPUB000001", "pub", "png", &[], &[FolderId(1)]);
    seed_item(&state, 2, "MGVLT000002", "vlt", "png", &[], &[FolderId(2)]);
    sql(
        &state,
        "INSERT INTO tag_groups (id, name, color_hex) VALUES (1, 'VaultTouched', '#ff0000');
         INSERT INTO tags (id, name, group_id) VALUES
           (1, 'vault_only_tag', 1),
           (2, 'shared_tag', 1),
           (3, 'public_tag', NULL);
         INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES
           (2, 1, 0, 'user', 1000),
           (1, 2, 0, 'user', 1000),
           (2, 2, 0, 'user', 1000),
           (1, 3, 0, 'user', 1000);",
    );

    // Renaming vault-only tag returns `not_found`; renaming shared tag used on a locked item returns `forbidden`.
    let rename_vault = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_rename_tag".into(),
            arguments: json!({ "tag": "vault_only_tag", "new_name": "pwned_vault" }),
        },
    );
    assert!(!rename_vault.ok, "{rename_vault:?}");
    assert_eq!(rename_vault.payload["error"], json!("not_found"));

    let rename_shared = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_rename_tag".into(),
            arguments: json!({ "tag": "shared_tag", "new_name": "pwned_shared" }),
        },
    );
    assert!(!rename_shared.ok, "{rename_shared:?}");
    assert_eq!(rename_shared.payload["error"], json!("forbidden"));

    // Merging shared tag or vault-only tag (either as source or destination) is refused.
    let merge_shared_src = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_merge_tags".into(),
            arguments: json!({ "source": "shared_tag", "target": "public_tag" }),
        },
    );
    assert!(!merge_shared_src.ok, "{merge_shared_src:?}");
    assert_eq!(merge_shared_src.payload["error"], json!("forbidden"));

    let merge_into_shared = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_merge_tags".into(),
            arguments: json!({ "source": "public_tag", "target": "shared_tag" }),
        },
    );
    assert!(!merge_into_shared.ok, "{merge_into_shared:?}");
    assert_eq!(merge_into_shared.payload["error"], json!("forbidden"));

    let merge_into_vault = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_merge_tags".into(),
            arguments: json!({ "source": "public_tag", "target": "vault_only_tag" }),
        },
    );
    assert!(!merge_into_vault.ok, "{merge_into_vault:?}");

    // Group update/delete touching tags used on locked items is also refused.
    let update_group = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_update_tag_group".into(),
            arguments: json!({ "group": "1", "name": "RenamedGroup" }),
        },
    );
    assert!(!update_group.ok, "{update_group:?}");
    assert_eq!(update_group.payload["error"], json!("forbidden"));

    let delete_group = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_delete_tag_group".into(),
            arguments: json!({ "group": "1" }),
        },
    );
    assert!(!delete_group.ok, "{delete_group:?}");
    assert_eq!(delete_group.payload["error"], json!("forbidden"));

    // Public-only tag rename still succeeds cleanly.
    let rename_pub = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_rename_tag".into(),
            arguments: json!({ "tag": "public_tag", "new_name": "public_tag_renamed" }),
        },
    );
    assert!(rename_pub.ok, "{rename_pub:?}");

    // Verify locked item's tags were completely unmutated.
    let locked_tags: Vec<String> = {
        let db = state.db.lock().unwrap();
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT t.name FROM tags t JOIN item_tags it ON it.tag_id = t.id
                 WHERE it.item_id = 2 ORDER BY t.name",
            )
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(locked_tags, vec!["shared_tag", "vault_only_tag"]);
}

#[tokio::test]
async fn mcp_create_tag_and_reparent_hide_vault_tag_metadata_and_unify_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl", "read_only_mode": false }"#,
        ));
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"meta-pass\"}' WHERE id = 2;",
    );
    seed_item(&state, 1, "MTPUB000001", "pub", "png", &[], &[FolderId(1)]);
    seed_item(&state, 2, "MTVLT000002", "vlt", "png", &[], &[FolderId(2)]);
    sql(
        &state,
        "INSERT INTO tag_groups (id, name, color_hex) VALUES (7, 'TopSecretGroup', '#123456');
         INSERT INTO tags (id, name, group_id, parent_id) VALUES
           (41, 'SecretParentTag', 7, NULL),
           (42, 'SecretLeafTag', 7, 41),
           (50, 'PublicLeafTag', NULL, NULL);
         INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES
           (2, 42, 0, 'user', 1000),
           (1, 50, 0, 'user', 1000);",
    );

    // M3: `suzaku_create_tag` on existing vault-only tag returns generic conflict with zero metadata.
    let create_dup = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_create_tag".into(),
            arguments: json!({ "name": "SecretLeafTag" }),
        },
    );
    assert!(!create_dup.ok, "{create_dup:?}");
    assert_eq!(create_dup.payload["error"], json!("conflict"));
    let dup_str = create_dup.payload.to_string();
    for forbidden_marker in ["42", "41", "TopSecretGroup", "SecretParentTag", "parentId"] {
        assert!(
            !dup_str.contains(forbidden_marker),
            "create_tag leaked forbidden field in response"
        );
    }

    // L2: Hidden vs nonexistent tag produces identical error template in HTTP & MCP.
    let addr = spawn_router(lan_router(state.clone(), None)).await;
    let (st_hidden, body_hidden) = post_as(
        addr,
        "/api/tag/parent",
        PHONE,
        json!({ "name": "PublicLeafTag", "parentId": "SecretLeafTag" }),
    )
    .await;
    let (st_missing, body_missing) = post_as(
        addr,
        "/api/tag/parent",
        PHONE,
        json!({ "name": "PublicLeafTag", "parentId": "DoesNotExistTag" }),
    )
    .await;
    assert_eq!(st_hidden, StatusCode::NOT_FOUND);
    assert_eq!(st_missing, StatusCode::NOT_FOUND);
    assert_eq!(body_hidden["error"], json!("tag SecretLeafTag not found"));
    assert_eq!(
        body_missing["error"],
        json!("tag DoesNotExistTag not found")
    );

    let (st_hidden_id, body_hidden_id) = post_as(
        addr,
        "/api/tag/parent",
        PHONE,
        json!({ "id": 42, "parentId": null }),
    )
    .await;
    let (st_missing_id, body_missing_id) = post_as(
        addr,
        "/api/tag/parent",
        PHONE,
        json!({ "id": 99999, "parentId": null }),
    )
    .await;
    assert_eq!(st_hidden_id, StatusCode::NOT_FOUND);
    assert_eq!(st_missing_id, StatusCode::NOT_FOUND);
    assert_eq!(body_hidden_id["error"], json!("tag 42 not found"));
    assert_eq!(body_missing_id["error"], json!("tag 99999 not found"));

    let mcp_hidden_parent = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_create_tag".into(),
            arguments: json!({ "name": "BrandNewTag", "parent": "SecretParentTag" }),
        },
    );
    assert!(!mcp_hidden_parent.ok);
    assert_eq!(mcp_hidden_parent.payload["error"], json!("not_found"));
    assert_eq!(
        mcp_hidden_parent.payload["message"],
        json!("tag SecretParentTag not found")
    );
}

#[tokio::test]
async fn folder_list_recent_excludes_multi_homed_vault_items_matching_folder_list() {
    let state = DaemonState::open_in_memory().expect("open state");
    seed_folder(&state, 1, Some("F_PUB"), "Public", None);
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"recent-pass\"}' WHERE id = 2;",
    );
    seed_item(&state, 1, "RCPUB000001", "pub", "png", &[], &[FolderId(1)]);
    seed_item(
        &state,
        2,
        "RCMULTI0002",
        "multi",
        "png",
        &[],
        &[FolderId(1), FolderId(2)],
    );

    let addr = spawn_router(lan_router(state, None)).await;
    let (st, list) = get_authed_json(addr, "/api/folder/list", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{list}");
    let list_pub = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "F_PUB")
        .unwrap();
    assert_eq!(list_pub["itemCount"], json!(1));

    let (st, recent) = get_authed_json(addr, "/api/folder/listRecent", PHONE).await;
    assert_eq!(st, StatusCode::OK, "{recent}");
    let recent_pub = recent["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "F_PUB")
        .unwrap();
    assert_eq!(recent_pub["itemCount"], json!(1));
}

#[tokio::test]
async fn original_remove_location_parses_strictly_and_rejects_apng() {
    use image::ImageEncoder as _;

    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Minimal valid JPEG with GPS EXIF.
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes());
    tiff.extend_from_slice(&1u16.to_le_bytes());
    let gps_ifd_off: u32 = 8 + 2 + 12 + 4;
    let entry = |tag: u16, ty: u16, count: u32, val: u32| -> [u8; 12] {
        let mut e = [0u8; 12];
        e[0..2].copy_from_slice(&tag.to_le_bytes());
        e[2..4].copy_from_slice(&ty.to_le_bytes());
        e[4..8].copy_from_slice(&count.to_le_bytes());
        e[8..12].copy_from_slice(&val.to_le_bytes());
        e
    };
    tiff.extend_from_slice(&entry(0x8825, 4, 1, gps_ifd_off));
    tiff.extend_from_slice(&0u32.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes());
    let lat_off: u32 = gps_ifd_off + 2 + 4 * 12 + 4;
    let lon_off: u32 = lat_off + 24;
    tiff.extend_from_slice(&entry(0x0001, 2, 2, u32::from_le_bytes(*b"N\0\0\0")));
    tiff.extend_from_slice(&entry(0x0002, 5, 3, lat_off));
    tiff.extend_from_slice(&entry(0x0003, 2, 2, u32::from_le_bytes(*b"E\0\0\0")));
    tiff.extend_from_slice(&entry(0x0004, 5, 3, lon_off));
    tiff.extend_from_slice(&0u32.to_le_bytes());
    for deg in [35u32, 139u32] {
        for (num, den) in [(deg, 1u32), (0, 1), (0, 1)] {
            tiff.extend_from_slice(&num.to_le_bytes());
            tiff.extend_from_slice(&den.to_le_bytes());
        }
    }
    let rgb = image::RgbImage::from_pixel(4, 4, image::Rgb([10, 20, 30]));
    let mut jpg = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 90);
    enc.set_exif_metadata(tiff).expect("set exif");
    enc.write_image(rgb.as_raw(), 4, 4, image::ExtendedColorType::Rgb8)
        .expect("encode jpeg");
    let jpg_dir = dir.path().join("uploads").join("STRICTJPG01.info");
    fs::create_dir_all(&jpg_dir).unwrap();
    fs::write(jpg_dir.join("photo.jpg"), &jpg).unwrap();

    // 2. Minimal PNG with an `acTL` chunk inserted right after `IHDR` (APNG).
    let mut png_base = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png_base)
        .write_image(rgb.as_raw(), 4, 4, image::ExtendedColorType::Rgb8)
        .expect("encode png");
    let ihdr_len = u32::from_be_bytes(png_base[8..12].try_into().unwrap()) as usize;
    let insert_at = 8 + 4 + 4 + ihdr_len + 4;
    let mut apng = Vec::new();
    apng.extend_from_slice(&png_base[..insert_at]);
    // Chunk: length=8, type=acTL, num_frames=2, num_plays=0, dummy crc
    apng.extend_from_slice(&8u32.to_be_bytes());
    apng.extend_from_slice(b"acTL");
    apng.extend_from_slice(&2u32.to_be_bytes());
    apng.extend_from_slice(&0u32.to_be_bytes());
    apng.extend_from_slice(&0u32.to_be_bytes());
    apng.extend_from_slice(&png_base[insert_at..]);
    let apng_dir = dir.path().join("uploads").join("STRICTAPNG2.info");
    fs::create_dir_all(&apng_dir).unwrap();
    fs::write(apng_dir.join("anim.png"), &apng).unwrap();

    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    seed_item(&state, 1, "STRICTJPG01", "photo", "jpg", &[], &[]);
    seed_item(&state, 2, "STRICTAPNG2", "anim", "png", &[], &[]);

    let addr = spawn_router(lan_router(state, None)).await;
    let client = reqwest::Client::new();

    // M1: case-insensitive `True` / `TRUE` strips GPS; `false` / `0` returns raw; invalid values return 400.
    for val in ["True", "TRUE"] {
        let resp = client
            .get(rpc_url(
                addr,
                &format!("/api/item/original?id=STRICTJPG01&removeLocation={val}"),
            ))
            .bearer_auth(PHONE)
            .send()
            .await
            .expect("true");
        assert_eq!(resp.status(), StatusCode::OK, "val={val}");
        let bytes = resp.bytes().await.unwrap();
        let tmp = dir.path().join(format!("out_{val}.jpg"));
        fs::write(&tmp, &bytes).unwrap();
        let exif = phoenix_media::exif_meta::read_camera_exif(&tmp);
        assert!(
            exif.as_ref().and_then(|e| e.gps_latitude).is_none()
                && exif.as_ref().and_then(|e| e.gps_longitude).is_none(),
            "GPS leaked for val={val}: {exif:?}"
        );
    }
    for val in ["false", "FALSE", "0"] {
        let resp = client
            .get(rpc_url(
                addr,
                &format!("/api/item/original?id=STRICTJPG01&removeLocation={val}"),
            ))
            .bearer_auth(PHONE)
            .send()
            .await
            .expect("false");
        assert_eq!(resp.status(), StatusCode::OK, "val={val}");
        assert_eq!(resp.bytes().await.unwrap().as_ref(), jpg.as_slice());
    }
    for bad in ["yes", "on", "2", ""] {
        let resp = client
            .get(rpc_url(
                addr,
                &format!("/api/item/original?id=STRICTJPG01&removeLocation={bad}"),
            ))
            .bearer_auth(PHONE)
            .send()
            .await
            .expect("bad");
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "removeLocation={bad:?} must reject with 400, not fail open"
        );
    }

    // L5: APNG with `removeLocation=1` is rejected with 400 (instead of silently flattening).
    let apng_stripped = client
        .get(rpc_url(
            addr,
            "/api/item/original?id=STRICTAPNG2&removeLocation=1",
        ))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("apng noloc");
    assert_eq!(apng_stripped.status(), StatusCode::BAD_REQUEST);

    let apng_raw = client
        .get(rpc_url(addr, "/api/item/original?id=STRICTAPNG2"))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("apng raw");
    assert_eq!(apng_raw.status(), StatusCode::OK);

    // HEAD /api/item/original?removeLocation=1 validates without rendering: 200 for still JPEG,
    // 400 for APNG (fail-closed), and empty response body.
    let jpg_head = client
        .head(rpc_url(
            addr,
            "/api/item/original?id=STRICTJPG01&removeLocation=1",
        ))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("jpg head noloc");
    assert_eq!(jpg_head.status(), StatusCode::OK);
    assert!(
        jpg_head
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|e| e.ends_with("-noloc\""))
    );
    assert!(jpg_head.bytes().await.expect("empty body").is_empty());

    let apng_head = client
        .head(rpc_url(
            addr,
            "/api/item/original?id=STRICTAPNG2&removeLocation=1",
        ))
        .bearer_auth(PHONE)
        .send()
        .await
        .expect("apng head noloc");
    assert_eq!(apng_head.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn board_save_enforces_nested_expected_updated_at_conflict_and_rejects_mismatch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    let addr = spawn_router(lan_router(state, None)).await;

    let (st, created) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({ "board": { "name": "Nested Conflict Board", "items": [] } }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    let mut board = created["data"]["board"].clone();
    let initial_ts = board["updated_at_ms"].as_i64().unwrap();

    // Update once to advance `updated_at_ms`.
    board["name"] = json!("Updated V2");
    let (st, saved) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({ "board": board, "expectedUpdatedAtMs": initial_ts }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{saved}");
    let fresh_ts = saved["data"]["board"]["updated_at_ms"].as_i64().unwrap();
    assert!(fresh_ts >= initial_ts);

    // L3: Stale `expectedUpdatedAtMs` nested inside `{ "board": { ... } }` returns 409 Conflict.
    let mut nested_stale = saved["data"]["board"].clone();
    nested_stale["expectedUpdatedAtMs"] = json!(initial_ts - 1);
    let (st, conflict1) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({ "board": nested_stale }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{conflict1}");
    assert_eq!(conflict1["updatedAtMs"], json!(fresh_ts));

    // Stale `base_updated_at_ms` nested inside `{ "board": { ... } }` also returns 409 Conflict.
    let mut nested_base = saved["data"]["board"].clone();
    nested_base["base_updated_at_ms"] = json!(initial_ts - 1);
    let (st, conflict2) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({ "board": nested_base }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{conflict2}");

    // Disagreeing top-level vs nested values return 400 Bad Request.
    let mut nested_disagree = saved["data"]["board"].clone();
    nested_disagree["expectedUpdatedAtMs"] = json!(initial_ts - 1);
    let (st, bad) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({ "board": nested_disagree, "expectedUpdatedAtMs": fresh_ts }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}");

    // Matching nested `expectedUpdatedAtMs` succeeds with 200 OK.
    let mut nested_ok = saved["data"]["board"].clone();
    nested_ok["name"] = json!("Updated V3");
    nested_ok["expectedUpdatedAtMs"] = json!(fresh_ts);
    let (st, ok_resp) = post_as(
        addr,
        "/api/board/save",
        PHONE,
        json!({ "board": nested_ok }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ok_resp}");
    assert_eq!(ok_resp["data"]["board"]["name"], json!("Updated V3"));
}

#[tokio::test]
async fn locked_item_reads_return_uniform_not_found_matching_missing_items() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_mcp_settings(settings_file(
            dir.path(),
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl" }"#,
        ));
    seed_folder(&state, 2, Some("F_VLT"), "Vault", None);
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"unif-pass\"}' WHERE id = 2;",
    );
    seed_item(
        &state,
        10,
        "UNIFLOCK001",
        "secret",
        "png",
        &[],
        &[FolderId(2)],
    );

    let addr = spawn_router(lan_router(state.clone(), None)).await;

    for (locked_path, missing_path) in [
        (
            "/api/item/info?id=UNIFLOCK001",
            "/api/item/info?id=UNIFMISS001",
        ),
        (
            "/api/item/comments?id=UNIFLOCK001",
            "/api/item/comments?id=UNIFMISS001",
        ),
    ] {
        let (st_l, body_l) = get_authed_json(addr, locked_path, PHONE).await;
        let (st_m, body_m) = get_authed_json(addr, missing_path, PHONE).await;
        assert_eq!(st_l, StatusCode::NOT_FOUND, "{body_l}");
        assert_eq!(st_m, StatusCode::NOT_FOUND, "{body_m}");
        assert_eq!(
            body_l["error"]
                .as_str()
                .unwrap()
                .replace("UNIFLOCK001", "X"),
            body_m["error"]
                .as_str()
                .unwrap()
                .replace("UNIFMISS001", "X")
        );
    }

    let mcp_locked = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_get_item".into(),
            arguments: json!({ "item_id": 10 }),
        },
    );
    let mcp_missing = dispatch_mcp_tool_with_state(
        &state,
        &McpToolCall {
            name: "suzaku_get_item".into(),
            arguments: json!({ "item_id": 99999 }),
        },
    );
    assert!(!mcp_locked.ok && !mcp_missing.ok);
    assert_eq!(mcp_locked.payload["error"], json!("not_found"));
    assert_eq!(mcp_missing.payload["error"], json!("not_found"));
    assert_eq!(
        mcp_locked.payload["message"]
            .as_str()
            .unwrap()
            .replace("10", "X"),
        mcp_missing.payload["message"]
            .as_str()
            .unwrap()
            .replace("99999", "X")
    );
}

#[tokio::test]
async fn item_list_dsl_shape_panoramic_excludes_standard_landscape_and_matches_two_to_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DaemonState::open(&dir.path().join("phoenix.db"))
        .expect("open state")
        .with_data_dir(dir.path().to_path_buf());
    {
        let db = state.lock_db().unwrap();
        for (id, name, w, h) in [
            (1u32, "hd_16_9", 1920u32, 1080u32),
            (2, "photo_4_3", 1200, 900),
            (3, "square", 1000, 1000),
            (4, "portrait", 900, 2000),
            (5, "pano_exact", 2000, 1000),
            (6, "pano_wide", 3840, 1200),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms)
                     VALUES (?1, ?2, ?3, 'jpg', 'image', 100, ?4, ?5, ?1, ?1)",
                    rusqlite::params![id, format!("HTTPPANO{id:04}"), name, w, h],
                )
                .unwrap();
        }
    }
    let addr = spawn_router(lan_router(state, None)).await;

    for dsl in ["shape:panoramic", "shape:panorama", "shape:pano"] {
        let (status, body) =
            get_authed_json(addr, &format!("/api/item/list?dsl={dsl}"), PHONE).await;
        assert_eq!(status, StatusCode::OK, "{dsl}");
        let mut names: Vec<String> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["name"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["pano_exact".to_string(), "pano_wide".to_string()],
            "HTTP /api/item/list must filter {dsl} strictly at >= 2:1"
        );
    }

    let (status, landscape) =
        get_authed_json(addr, "/api/item/list?dsl=shape:landscape", PHONE).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(landscape["data"].as_array().unwrap().len(), 4);
}
