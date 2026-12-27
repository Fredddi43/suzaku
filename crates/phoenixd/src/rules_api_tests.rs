//! Integration tests for Smart Auto-Filing Rules (`/api/rules/*`) and the capture/upload
//! auto-filing hook. Child of `api_tests` so it shares HTTP helpers and fixtures.

use super::*;

const RULES_TOKEN: &str = "rules-local-token";

fn write_settings(dir: &FsPath, body: &str) -> std::path::PathBuf {
    let path = dir.join("desktop_settings.json");
    fs::write(&path, body).expect("write desktop_settings.json");
    path
}

fn seed_locked_folder(state: &DaemonState, id: u32, eagle_id: &str, name: &str) {
    seed_folder(state, id, Some(eagle_id), name, None);
    sql(
        state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"secret-hash\"}}' WHERE id = {id}"
        ),
    );
}

fn item_tags(state: &DaemonState, id: u32) -> Vec<String> {
    let db = state.db.lock().expect("lock db");
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT t.name FROM item_tags it
             JOIN tags t ON t.id = it.tag_id
             WHERE it.item_id = ?1
             ORDER BY t.name ASC",
        )
        .expect("prepare");
    stmt.query_map([id], |row| row.get(0))
        .expect("query")
        .map(|r| r.expect("tag"))
        .collect()
}

fn item_folders(state: &DaemonState, id: u32) -> Vec<u32> {
    let db = state.db.lock().expect("lock db");
    let mut stmt = db
        .conn()
        .prepare("SELECT folder_id FROM item_folders WHERE item_id = ?1 ORDER BY folder_id ASC")
        .expect("prepare");
    stmt.query_map([id], |row| row.get(0))
        .expect("query")
        .map(|r| r.expect("folder"))
        .collect()
}

fn item_rating_fav(state: &DaemonState, id: u32) -> (u8, bool) {
    let db = state.db.lock().expect("lock db");
    db.conn()
        .query_row(
            "SELECT rating, favourite FROM items WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("rating/fav")
}

async fn get_no_auth(addr: SocketAddr, path: &str) -> (StatusCode, Value) {
    let response = reqwest::get(rpc_url(addr, path)).await.expect("GET");
    let status = response.status();
    let body = response.json().await.expect("json");
    (status, body)
}

async fn post_no_auth(addr: SocketAddr, path: &str, body: Value) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .post(rpc_url(addr, path))
        .json(&body)
        .send()
        .await
        .expect("POST");
    let status = response.status();
    let body = response.json().await.expect("json");
    (status, body)
}

async fn get_with_token(addr: SocketAddr, path: &str, token: &str) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(rpc_url(addr, path))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await
        .expect("GET");
    let status = response.status();
    let body = response.json().await.expect("json");
    (status, body)
}

fn tiny_png() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(32, 16, image::Rgba([40, 120, 220, 255]));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("encode png");
    out
}

#[tokio::test]
async fn rules_routes_require_bearer_auth_401() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());
    let addr = spawn_router(build_router_with_options(
        state,
        RouterOptions {
            bearer_token: Some(RULES_TOKEN.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;

    let (status, _) = get_no_auth(addr, "/api/rules/list").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for (path, body) in [
        ("/api/rules/save", json!({ "name": "Test" })),
        ("/api/rules/delete", json!({ "id": "r1" })),
        ("/api/rules/preview", json!({})),
        ("/api/rules/apply", json!({})),
    ] {
        let (status, _) = post_no_auth(addr, path, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} must require auth");
    }

    let (status, body) = get_with_token(addr, "/api/rules/list", RULES_TOKEN).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["rules"], json!([]));
}

#[tokio::test]
async fn rules_and_captures_respect_read_only_mode_423() {
    let dir = tempfile::tempdir().expect("dir");
    let settings = write_settings(dir.path(), r#"{ "read_only_mode": true }"#);
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path())
        .with_mcp_settings(settings);
    seed_folder(&state, 1, Some("FLDR00000001"), "Inbox", None);
    let addr = spawn_router(build_router_with_options(
        state,
        RouterOptions {
            bearer_token: Some(RULES_TOKEN.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;

    let sample_rule = json!({
        "id": "r-ro",
        "name": "PNG Rule",
        "enabled": true,
        "priority": 10,
        "match_mode": "all",
        "conditions": [{ "type": "extension_in", "value": ["png"] }],
        "actions": [{ "type": "add_tags", "tags": ["png"] }],
        "stop_on_match": false
    });

    for (path, body) in [
        ("/api/rules/save", sample_rule.clone()),
        ("/api/rules/delete", json!({ "id": "r-ro" })),
        ("/api/rules/apply", json!({})),
        (
            "/api/item/addBookmark",
            json!({ "url": "https://example.com/a", "name": "bm" }),
        ),
        (
            "/api/item/upload",
            json!({
                "filename": "pic.png",
                "dataBase64": base64::engine::general_purpose::STANDARD.encode(tiny_png())
            }),
        ),
    ] {
        let (status, reply) = post_as(addr, path, RULES_TOKEN, body).await;
        assert_eq!(
            status,
            StatusCode::LOCKED,
            "{path} must return 423: {reply}"
        );
    }

    // Preview is read-only and still succeeds in Read-Only Mode.
    let (status, preview) = post_as(addr, "/api/rules/preview", RULES_TOKEN, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{preview}");

    // Turning Read-Only Mode off allows saving immediately.
    write_settings(dir.path(), r#"{ "read_only_mode": false }"#);
    let (status, saved) = post_as(addr, "/api/rules/save", RULES_TOKEN, sample_rule).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
}

#[tokio::test]
async fn rules_reject_locked_folders_and_skip_locked_items_on_preview_apply_and_undo() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());

    seed_folder(&state, 1, Some("FLDR_OPEN_01"), "Art", None);
    seed_locked_folder(&state, 2, "FLDR_LOCK_01", "Vault");
    seed_folder(
        &state,
        3,
        Some("FLDR_LOCK_CH"),
        "VaultChild",
        Some(FolderId(2)),
    );

    // Item 1: unprotected Pixiv PNG (landscape 1920x1080)
    seed_item(&state, 1, "ITEM00000001", "hero_sketch", "png", &[], &[]);
    sql(
        &state,
        "UPDATE items SET url = 'https://www.pixiv.net/artworks/42', width = 1920, height = 1080 WHERE id = 1",
    );
    // Item 2: unprotected non-matching JPG
    seed_item(&state, 2, "ITEM00000002", "notes", "jpg", &[], &[]);
    // Item 3: inside password-locked Vault — matches domain/ext but MUST be skipped!
    seed_item(
        &state,
        3,
        "ITEM00000003",
        "secret_sketch",
        "png",
        &[],
        &[FolderId(2)],
    );
    sql(
        &state,
        "UPDATE items SET url = 'https://www.pixiv.net/artworks/99', width = 1920, height = 1080 WHERE id = 3",
    );

    let addr = spawn_router(build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(RULES_TOKEN.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;

    // Attempting to save a rule targeting a locked folder or its descendant fails with 403.
    for locked_target in ["FLDR_LOCK_01", "FLDR_LOCK_CH"] {
        let (status, err) = post_as(
            addr,
            "/api/rules/save",
            RULES_TOKEN,
            json!({
                "id": "r-locked",
                "name": "Bad Locked Target",
                "enabled": true,
                "priority": 1,
                "match_mode": "all",
                "conditions": [{ "type": "extension_in", "value": ["png"] }],
                "actions": [{ "type": "add_to_folder", "folder_id": locked_target }],
                "stop_on_match": false
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{locked_target}: {err}");
    }

    // Invalid rule (empty conditions) returns 400.
    let (status, _) = post_as(
        addr,
        "/api/rules/save",
        RULES_TOKEN,
        json!({
            "name": "Empty",
            "conditions": [],
            "actions": [{ "type": "set_favourite", "favourite": true }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Save a valid rule targeting unlocked folder + tags + star + favourite.
    let (status, saved) = post_as(
        addr,
        "/api/rules/save",
        RULES_TOKEN,
        json!({
            "id": "pixiv-rule",
            "name": "Pixiv Landscape PNGs",
            "enabled": true,
            "priority": 5,
            "match_mode": "all",
            "conditions": [
                { "type": "domain_contains", "value": "pixiv.net" },
                { "type": "extension_in", "value": ["png"] },
                { "type": "orientation", "value": "landscape" }
            ],
            "actions": [
                { "type": "add_tags", "tags": ["pixiv", "landscape"] },
                { "type": "add_to_folder", "folder_id": "FLDR_OPEN_01" },
                { "type": "set_star", "star": 5, "only_if_unrated": true },
                { "type": "set_favourite", "favourite": true }
            ],
            "stop_on_match": false
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["data"]["rulesCount"], 1);

    // Preview scans only the 2 unprotected items (item 3 in Vault excluded) and matches item 1.
    let (status, preview) = post_as(addr, "/api/rules/preview", RULES_TOKEN, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["data"]["scannedCount"], 2);
    assert_eq!(preview["data"]["matchedCount"], 1);
    assert_eq!(preview["data"]["sample"][0]["itemId"], "ITEM00000001");
    assert_eq!(
        preview["data"]["sample"][0]["addTags"],
        json!(["pixiv", "landscape"])
    );
    assert_eq!(
        preview["data"]["sample"][0]["addFolders"],
        json!(["FLDR_OPEN_01"])
    );
    assert_eq!(preview["data"]["sample"][0]["setStar"], 5);
    assert_eq!(preview["data"]["sample"][0]["setFavourite"], true);
    // Dry-run left DB unchanged.
    assert!(item_tags(&state, 1).is_empty());

    // Apply applies transactionally with a ChangeSet ID.
    let (status, applied) = post_as(addr, "/api/rules/apply", RULES_TOKEN, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let cs_id = applied["data"]["changeSetId"]
        .as_u64()
        .expect("changeSetId");
    assert_eq!(applied["data"]["matchedItems"], 1);
    assert_eq!(applied["data"]["appliedOps"], 5);

    assert_eq!(item_tags(&state, 1), vec!["landscape", "pixiv"]);
    assert_eq!(item_folders(&state, 1), vec![1]);
    assert_eq!(item_rating_fav(&state, 1), (5, true));
    // Locked item 3 was never touched.
    assert!(item_tags(&state, 3).is_empty());
    assert_eq!(item_folders(&state, 3), vec![2]);
    assert_eq!(item_rating_fav(&state, 3), (0, false));

    // Second apply is a no-op.
    let (status, again) = post_as(addr, "/api/rules/apply", RULES_TOKEN, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["data"]["matchedItems"], 0);
    assert_eq!(again["data"]["changeSetId"], Value::Null);

    // Undo via /api/changeset/undo reverts all 5 ops!
    let (status, undone) = post_as(
        addr,
        "/api/changeset/undo",
        RULES_TOKEN,
        json!({ "changeSetId": cs_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone}");
    assert_eq!(undone["data"]["undoneOps"], 5);
    assert!(item_tags(&state, 1).is_empty());
    assert!(item_folders(&state, 1).is_empty());
    assert_eq!(item_rating_fav(&state, 1), (0, false));

    // Now lock FLDR_OPEN_01 AFTER the rule was saved: apply must skip the locked folder action!
    sql(
        &state,
        "UPDATE folders SET eagle_extra_json = '{\"password\":\"later-lock\"}' WHERE id = 1",
    );
    state.bump_folder_rev();
    let (status, after_lock) = post_as(addr, "/api/rules/apply", RULES_TOKEN, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{after_lock}");
    assert_eq!(after_lock["data"]["skippedLockedFolders"], 1);
    assert!(
        item_folders(&state, 1).is_empty(),
        "must not file into a newly locked folder"
    );
    assert_eq!(item_tags(&state, 1), vec!["landscape", "pixiv"]);

    // Delete rule works and 404s on repeat.
    let (status, del) = post_as(
        addr,
        "/api/rules/delete",
        RULES_TOKEN,
        json!({ "id": "pixiv-rule" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{del}");
    assert_eq!(del["data"]["rulesCount"], 0);
    let (status, _) = post_as(
        addr,
        "/api/rules/delete",
        RULES_TOKEN,
        json!({ "id": "pixiv-rule" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn capture_and_upload_routes_trigger_auto_filing_rules() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());
    seed_folder(&state, 10, Some("FLDR_PIXIV_1"), "Pixiv", None);
    seed_folder(&state, 11, Some("FLDR_MARKS_1"), "Bookmarks", None);
    seed_folder(&state, 12, Some("FLDR_LOCAL_1"), "LocalImports", None);
    seed_locked_folder(&state, 13, "FLDR_LOCK_99", "Secret");

    // Persist rules directly (including one targeting a locked folder to prove capture skips it).
    let rules = vec![
        phoenix_core::auto_filing::AutoFilingRule {
            id: "r-domain".into(),
            name: "ArtStation / Pixiv".into(),
            enabled: true,
            priority: 1,
            match_mode: phoenix_core::auto_filing::MatchMode::Any,
            conditions: vec![
                phoenix_core::auto_filing::RuleCondition::DomainContains("pixiv.net".into()),
                phoenix_core::auto_filing::RuleCondition::DomainContains("artstation.com".into()),
            ],
            actions: vec![
                phoenix_core::auto_filing::RuleAction::AddTags {
                    tags: vec!["auto-art".into()],
                },
                phoenix_core::auto_filing::RuleAction::AddToFolder {
                    folder_id: "FLDR_PIXIV_1".into(),
                },
                phoenix_core::auto_filing::RuleAction::AddToFolder {
                    folder_id: "FLDR_LOCK_99".into(),
                },
                phoenix_core::auto_filing::RuleAction::SetStar {
                    star: 4,
                    only_if_unrated: true,
                },
                phoenix_core::auto_filing::RuleAction::SetFavourite { favourite: true },
            ],
            stop_on_match: false,
        },
        phoenix_core::auto_filing::AutoFilingRule {
            id: "r-bookmark".into(),
            name: "Bookmarks".into(),
            enabled: true,
            priority: 2,
            match_mode: phoenix_core::auto_filing::MatchMode::All,
            conditions: vec![phoenix_core::auto_filing::RuleCondition::ExtensionIn(vec![
                "url".into(),
            ])],
            actions: vec![
                phoenix_core::auto_filing::RuleAction::AddTags {
                    tags: vec!["bookmark".into()],
                },
                phoenix_core::auto_filing::RuleAction::AddToFolder {
                    folder_id: "FLDR_MARKS_1".into(),
                },
            ],
            stop_on_match: false,
        },
        phoenix_core::auto_filing::AutoFilingRule {
            id: "r-glob".into(),
            name: "Ref Sheet Glob".into(),
            enabled: true,
            priority: 3,
            match_mode: phoenix_core::auto_filing::MatchMode::All,
            conditions: vec![phoenix_core::auto_filing::RuleCondition::NameMatchesGlob(
                "refsheet_*".into(),
            )],
            actions: vec![
                phoenix_core::auto_filing::RuleAction::AddTags {
                    tags: vec!["reference".into()],
                },
                phoenix_core::auto_filing::RuleAction::AddToFolder {
                    folder_id: "FLDR_LOCAL_1".into(),
                },
            ],
            stop_on_match: false,
        },
    ];
    phoenix_core::auto_filing::save_rules(dir.path(), &rules).expect("save rules");

    let addr = spawn_router(build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(RULES_TOKEN.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;

    // 1. /api/item/upload triggers domain rule, skips locked folder, sets star/fav/tag/folder.
    let png1 = tiny_png();
    let (status, up) = post_as(
        addr,
        "/api/item/upload",
        RULES_TOKEN,
        json!({
            "filename": "concept.png",
            "url": "https://www.pixiv.net/en/artworks/777",
            "tags": ["manual"],
            "dataBase64": base64::engine::general_purpose::STANDARD.encode(&png1)
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{up}");
    let up_id = up["data"]["numericId"].as_u64().expect("id") as u32;
    assert_eq!(item_tags(&state, up_id), vec!["auto-art", "manual"]);
    assert_eq!(item_folders(&state, up_id), vec![10]); // unlocked only, NOT 13!
    assert_eq!(item_rating_fav(&state, up_id), (4, true));

    // 2. /api/item/addFromURL (data URL + website + existing star 2) respects only_if_unrated!
    let mut png2 = tiny_png();
    // Make bytes distinct from png1 so it isn't deduplicated.
    let img2 = image::RgbaImage::from_pixel(24, 24, image::Rgba([200, 50, 90, 255]));
    png2.clear();
    image::DynamicImage::ImageRgba8(img2)
        .write_to(
            &mut std::io::Cursor::new(&mut png2),
            image::ImageFormat::Png,
        )
        .expect("png2");
    let data_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png2)
    );
    let (status, cap_url) = post_as(
        addr,
        "/api/item/addFromURL",
        RULES_TOKEN,
        json!({
            "url": data_url,
            "name": "artstation_piece",
            "website": "https://www.artstation.com/artwork/abc",
            "star": 2
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cap_url}");
    let url_id = cap_url["data"]["numericId"].as_u64().expect("id") as u32;
    assert_eq!(item_tags(&state, url_id), vec!["auto-art"]);
    assert_eq!(item_folders(&state, url_id), vec![10]);
    // Star stayed 2 because only_if_unrated = true; favourite became true.
    assert_eq!(item_rating_fav(&state, url_id), (2, true));

    // 3. /api/item/addBookmark triggers extension_in ["url"] rule.
    let (status, bm) = post_as(
        addr,
        "/api/item/addBookmark",
        RULES_TOKEN,
        json!({
            "url": "https://example.org/palette-guide",
            "name": "Palette Guide"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bm}");
    let bm_id = bm["data"]["numericId"].as_u64().expect("id") as u32;
    assert_eq!(item_tags(&state, bm_id), vec!["bookmark"]);
    assert_eq!(item_folders(&state, bm_id), vec![11]);

    // 4. /api/item/addFromPath triggers NameMatchesGlob rule.
    let local_dir = tempfile::tempdir().expect("local dir");
    let local_file = local_dir.path().join("refsheet_mecha.png");
    let img3 = image::RgbaImage::from_pixel(40, 20, image::Rgba([10, 200, 100, 255]));
    img3.save(&local_file).expect("save local png");
    let (status, cap_path) = post_as(
        addr,
        "/api/item/addFromPath",
        RULES_TOKEN,
        json!({
            "path": local_file.to_string_lossy(),
            "name": "refsheet_mecha"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cap_path}");
    let path_id = cap_path["data"]["numericId"].as_u64().expect("id") as u32;
    assert_eq!(item_tags(&state, path_id), vec!["reference"]);
    assert_eq!(item_folders(&state, path_id), vec![12]);
}

#[tokio::test]
async fn capture_into_unlocked_password_protected_folder_skips_auto_filing() {
    use sha2::Digest as _;
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());

    let pw = "vault-secret-123";
    let pw_hex: String = sha2::Sha256::digest(pw.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    seed_folder(&state, 20, Some("FLDR_PUBLIC_1"), "Public", None);
    seed_folder(&state, 21, Some("FLDR_VAULT_1"), "Vault", None);
    sql(
        &state,
        &format!(
            "UPDATE folders SET eagle_extra_json = '{{\"password\":\"{pw_hex}\"}}' WHERE id = 21"
        ),
    );
    seed_folder(
        &state,
        22,
        Some("FLDR_VAULT_CHILD"),
        "VaultChild",
        Some(FolderId(21)),
    );

    let rules = vec![phoenix_core::auto_filing::AutoFilingRule {
        id: "r-all-png".into(),
        name: "All PNGs".into(),
        enabled: true,
        priority: 1,
        match_mode: phoenix_core::auto_filing::MatchMode::All,
        conditions: vec![phoenix_core::auto_filing::RuleCondition::ExtensionIn(vec![
            "png".into(),
        ])],
        actions: vec![
            phoenix_core::auto_filing::RuleAction::AddTags {
                tags: vec!["leaked-auto-tag".into()],
            },
            phoenix_core::auto_filing::RuleAction::AddToFolder {
                folder_id: "FLDR_PUBLIC_1".into(),
            },
            phoenix_core::auto_filing::RuleAction::SetStar {
                star: 5,
                only_if_unrated: false,
            },
            phoenix_core::auto_filing::RuleAction::SetFavourite { favourite: true },
        ],
        stop_on_match: false,
    }];
    phoenix_core::auto_filing::save_rules(dir.path(), &rules).expect("save rules");

    let addr = spawn_router(build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(RULES_TOKEN.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;

    // Unlock the password-protected folder for this session.
    let (status, unlocked) = post_as(
        addr,
        "/api/folder/unlock",
        RULES_TOKEN,
        json!({ "folderId": "FLDR_VAULT_1", "password": pw }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{unlocked}");

    // Upload directly into the unlocked password-protected folder and its child folder.
    for (idx, target_folder, expected_folder_id) in [
        (1u8, "FLDR_VAULT_1", 21u32),
        (2u8, "FLDR_VAULT_CHILD", 22u32),
    ] {
        let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([idx * 50, 80, 120, 255]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("png");
        let (status, up) = post_as(
            addr,
            "/api/item/upload",
            RULES_TOKEN,
            json!({
                "filename": format!("private_{idx}.png"),
                "folderId": target_folder,
                "dataBase64": base64::engine::general_purpose::STANDARD.encode(&bytes)
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{target_folder}: {up}");
        let item_id = up["data"]["numericId"].as_u64().expect("id") as u32;
        assert!(
            item_tags(&state, item_id).is_empty(),
            "auto-filing must not tag items captured into password-protected folder {target_folder}"
        );
        assert_eq!(
            item_folders(&state, item_id),
            vec![expected_folder_id],
            "auto-filing must not cross-file items captured into password-protected folder {target_folder}"
        );
        assert_eq!(item_rating_fav(&state, item_id), (0, false));
    }
}

#[tokio::test]
async fn rules_routes_reject_browser_extension_origin_403() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());
    let addr = spawn_router(build_router_with_options(
        state,
        RouterOptions {
            bearer_token: Some(RULES_TOKEN.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;

    let ext_origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";
    let client = reqwest::Client::new();

    let get_resp = client
        .get(rpc_url(addr, "/api/rules/list"))
        .header(header::ORIGIN, ext_origin)
        .header(header::AUTHORIZATION, format!("Bearer {RULES_TOKEN}"))
        .send()
        .await
        .expect("GET");
    assert_eq!(get_resp.status(), StatusCode::FORBIDDEN);

    for (path, body) in [
        ("/api/rules/save", json!({ "name": "ExtRule" })),
        ("/api/rules/delete", json!({ "id": "r1" })),
        ("/api/rules/preview", json!({})),
        ("/api/rules/apply", json!({})),
    ] {
        let post_resp = client
            .post(rpc_url(addr, path))
            .header(header::ORIGIN, ext_origin)
            .header(header::AUTHORIZATION, format!("Bearer {RULES_TOKEN}"))
            .json(&body)
            .send()
            .await
            .expect("POST");
        assert_eq!(
            post_resp.status(),
            StatusCode::FORBIDDEN,
            "browser extension origin must get 403 on {path}"
        );

        let opt_resp = client
            .request(reqwest::Method::OPTIONS, rpc_url(addr, path))
            .header(header::ORIGIN, ext_origin)
            .header("Access-Control-Request-Method", "POST")
            .send()
            .await
            .expect("OPTIONS");
        assert_eq!(
            opt_resp.status(),
            StatusCode::FORBIDDEN,
            "browser extension preflight must get 403 on {path}"
        );
    }
}

#[tokio::test]
async fn rules_save_rejects_untrimmed_id_control_chars_and_apply_reuses_nocase_tags() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());
    seed_item(&state, 1, "ITEM_CASE_01", "sketch", "png", &[], &[]);
    // Pre-seed a capitalized tag "Pixiv" so apply must reuse it case-insensitively.
    sql(
        &state,
        "INSERT INTO tags (name, group_id) VALUES ('Pixiv', NULL)",
    );

    let addr = spawn_router(build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(RULES_TOKEN.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;

    // Untrimmed rule IDs and whitespace-only IDs must return 400.
    for bad_id in [" spaced ", "lead", "   "] {
        let id_val = if bad_id == "lead" { " lead" } else { bad_id };
        let (status, _) = post_as(
            addr,
            "/api/rules/save",
            RULES_TOKEN,
            json!({
                "id": id_val,
                "name": "Valid Name",
                "conditions": [{ "type": "extension_in", "value": ["png"] }],
                "actions": [{ "type": "set_favourite", "favourite": true }]
            }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "bad id `{id_val:?}` must be rejected"
        );
    }

    // Control characters in rule name must return 400.
    let (status, _) = post_as(
        addr,
        "/api/rules/save",
        RULES_TOKEN,
        json!({
            "id": "ctrl-rule",
            "name": "Bad\nName",
            "conditions": [{ "type": "extension_in", "value": ["png"] }],
            "actions": [{ "type": "set_favourite", "favourite": true }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Save a rule adding lowercase "pixiv"; apply must reuse existing "Pixiv" via COLLATE NOCASE.
    let (status, saved) = post_as(
        addr,
        "/api/rules/save",
        RULES_TOKEN,
        json!({
            "id": "nocase-rule",
            "name": "NoCase Tag Reuse",
            "conditions": [{ "type": "extension_in", "value": ["png"] }],
            "actions": [{ "type": "add_tags", "tags": ["pixiv"] }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");

    let (status, applied) = post_as(addr, "/api/rules/apply", RULES_TOKEN, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["appliedOps"], 1);
    assert_eq!(item_tags(&state, 1), vec!["Pixiv"]);
    let tag_count: i64 = state
        .db
        .lock()
        .expect("db")
        .conn()
        .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
        .expect("count");
    assert_eq!(tag_count, 1, "must reuse existing tag without duplicating");
}

#[test]
fn apply_change_set_guarded_closes_locked_folder_toctou() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());
    seed_folder(&state, 1, Some("FLDR_OPEN"), "Open", None);
    seed_locked_folder(&state, 2, "FLDR_LOCK", "Vault");
    seed_item(&state, 10, "ITEM_FREE", "free", "png", &[], &[]);
    seed_item(
        &state,
        11,
        "ITEM_LOCKED",
        "secret",
        "png",
        &[],
        &[FolderId(2)],
    );

    // Construct a ChangeSet simulating stale pre-lock evaluation containing:
    // - item 11 (now inside locked folder 2)
    // - item 10 targeting locked folder 2 AND unlocked folder 1
    let cs = phoenix_core::ChangeSet {
        id: phoenix_core::ChangeSetId(9001),
        summary: "TOCTOU test".into(),
        actor: phoenix_core::auto_filing::AUTO_FILING_ACTOR.into(),
        created_at_ms: 1000,
        state: phoenix_core::ChangeSetState::Proposed,
        ops: vec![
            phoenix_core::ChangeOp::SetFavourite {
                item_id: ItemId(11),
                favourite: true,
            },
            phoenix_core::ChangeOp::AddToFolder {
                item_id: ItemId(10),
                folder_id: FolderId(2),
            },
            phoenix_core::ChangeOp::AddToFolder {
                item_id: ItemId(10),
                folder_id: FolderId(1),
            },
        ],
    };

    let mut skipped = 0usize;
    let res = state
        .apply_change_set_guarded(cs, |db, ops| {
            crate::rules_api::filter_ops_against_locked_folders(db, ops, &mut skipped)
        })
        .expect("guarded apply");
    assert!(matches!(
        res,
        Some(phoenix_protocol::RpcResponse::ChangeSetApplied { applied_ops: 1, .. })
    ));
    assert_eq!(skipped, 1);
    assert_eq!(item_folders(&state, 10), vec![1]);
    assert_eq!(item_rating_fav(&state, 11), (0, false));
}

#[test]
fn undo_enforces_locked_folders_for_compact_and_legacy_ops_json() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());
    seed_folder(&state, 1, Some("FLDR_OPEN"), "Open", None);
    seed_locked_folder(&state, 2, "FLDR_LOCK", "Vault");
    seed_item(&state, 10, "ITEM_FREE", "free", "png", &[], &[]);

    let ops = vec![phoenix_core::ChangeOp::AddToFolder {
        item_id: ItemId(10),
        folder_id: FolderId(2),
    }];
    let cs = phoenix_core::ChangeSet {
        id: phoenix_core::ChangeSetId(9002),
        summary: "vault add".into(),
        actor: "assistant".into(),
        created_at_ms: 1000,
        state: phoenix_core::ChangeSetState::Proposed,
        ops: ops.clone(),
    };
    state.apply_change_set(cs).expect("apply change set");

    // 1. Newly applied change set has compact ops_json receipt; undo must reconstruct ops
    // from op_log.forward_json and refuse because folder 2 is password-locked.
    let err = state
        .undo_change_set_for_session(phoenix_core::ChangeSetId(9002), None, None)
        .expect_err("locked folder undo must be rejected for compact receipt");
    assert!(matches!(err, phoenix_core::PhoenixError::Unauthorized(_)));

    // 2. Overwrite ops_json with legacy JSON array; undo must still refuse.
    let legacy_json = serde_json::to_string(&ops).expect("serialize legacy ops");
    state
        .lock_db()
        .expect("lock db")
        .conn()
        .execute(
            "UPDATE change_sets SET ops_json = ?1 WHERE id = 9002",
            [&legacy_json],
        )
        .expect("write legacy ops_json");
    let err = state
        .undo_change_set_for_session(phoenix_core::ChangeSetId(9002), None, None)
        .expect_err("locked folder undo must be rejected for legacy ops_json");
    assert!(matches!(err, phoenix_core::PhoenixError::Unauthorized(_)));
}

#[tokio::test]
async fn preview_skips_unreferenced_join_tables_and_bulk_tags_commit_in_one_tx() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());
    seed_item(&state, 1, "ITEM00000001", "sketch", "png", &[], &[]);
    let addr = spawn_router(build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(RULES_TOKEN.to_string()),
            ..RouterOptions::default()
        },
    ))
    .await;

    // 1. Rules that only check extension + set star never touch `item_tags` or `item_folders`.
    // Verify with a dedicated DB where those tables are renamed away.
    {
        let isolated = DaemonState::open_in_memory()
            .expect("isolated")
            .with_data_dir(dir.path());
        seed_item(&isolated, 1, "ITEM_ISO_1", "sketch", "png", &[], &[]);
        sql(&isolated, "DROP TABLE item_tags; DROP TABLE item_folders;");
        let iso_addr = spawn_router(build_router_with_options(
            isolated,
            RouterOptions {
                bearer_token: Some(RULES_TOKEN.to_string()),
                ..RouterOptions::default()
            },
        ))
        .await;
        let (status, body) = post_as(
            iso_addr,
            "/api/rules/preview",
            RULES_TOKEN,
            json!({
                "rule": {
                    "id": "star-only",
                    "name": "Star PNG",
                    "enabled": true,
                    "priority": 1,
                    "match_mode": "all",
                    "conditions": [{ "type": "extension_in", "value": ["png"] }],
                    "actions": [{ "type": "set_star", "star": 5, "only_if_unrated": true }],
                    "stop_on_match": false
                }
            }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "preview must skip item_tags and item_folders when unreferenced: {body}"
        );
        assert_eq!(body["data"]["matchedCount"], 1);
    }

    // 2. Bulk tag creation during /api/rules/apply commits all new tags in a single SQLite
    // transaction (commit_hook fires once for the tag batch + once for the ChangeSet apply).
    let commits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let commits_hook = std::sync::Arc::clone(&commits);
        let mut db = state.db.lock().expect("db");
        db.conn_mut()
            .commit_hook(Some(move || {
                commits_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            }))
            .unwrap();
    }
    let (status, applied) = post_as(
        addr,
        "/api/rules/apply",
        RULES_TOKEN,
        json!({
            "rule": {
                "id": "bulk-tags",
                "name": "Bulk Tags",
                "enabled": true,
                "priority": 1,
                "match_mode": "all",
                "conditions": [{ "type": "extension_in", "value": ["png"] }],
                "actions": [{
                    "type": "add_tags",
                    "tags": ["t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8"]
                }],
                "stop_on_match": false
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["appliedOps"], 8);
    assert_eq!(item_tags(&state, 1).len(), 8);
    let total_commits = commits.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        total_commits <= 3,
        "creating 8 tags + applying changeset must commit in a tiny constant number of transactions, got {total_commits}"
    );
}

#[test]
fn evaluate_capture_rules_unlocked_does_not_acquire_db_write_lock() {
    let dir = tempfile::tempdir().expect("dir");
    let state = DaemonState::open_in_memory()
        .expect("open state")
        .with_data_dir(dir.path());
    let rule = phoenix_core::auto_filing::AutoFilingRule {
        id: "r-cap".into(),
        name: "Capture PNG".into(),
        enabled: true,
        priority: 1,
        match_mode: phoenix_core::auto_filing::MatchMode::All,
        conditions: vec![phoenix_core::auto_filing::RuleCondition::ExtensionIn(vec![
            "png".into(),
        ])],
        actions: vec![phoenix_core::auto_filing::RuleAction::AddTags {
            tags: vec!["captured".into()],
        }],
        stop_on_match: false,
    };
    phoenix_core::auto_filing::save_rules(dir.path(), &[rule]).expect("save rules");

    // Hold the global SQLite writer mutex while evaluating capture rules: if rules loading or
    // evaluation ever touched `state.db`, this would deadlock immediately.
    let _write_guard = state.db.lock().expect("lock writer");
    let input = phoenix_core::auto_filing::ItemInput {
        name: "shot".into(),
        ext: "png".into(),
        ..Default::default()
    };
    let plan = crate::rules_api::evaluate_capture_rules_unlocked(&state, &input);
    assert_eq!(plan.add_tags, vec!["captured"]);
}
