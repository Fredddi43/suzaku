// Shared by the CLI, desktop and daemon tests. Exercise their real entry points against
// the same files and a second connection, including an interrupted relation rewrite.
use std::fs;
use std::path::Path;

use phoenix_core::ItemId;
use phoenix_db::PhoenixDb;
use phoenix_db::items::ItemRepository;
use serde_json::json;

pub fn exercise(adopt: impl Fn(&Path, &Path) -> Result<(), String>) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Test.library");
    let path = temp.path().join("test.db");
    let info = root.join("images/ITEMAAAAAAAA1.info");
    fs::create_dir_all(&info).unwrap();
    let original = info.join("alpha.jpg");
    fs::write(&original, b"original").unwrap();
    let original_time = original.metadata().unwrap().modified().unwrap();
    let folders = ["F1", "F2", "F3", "F4", "F5"]
        .map(|id| json!({"id":id, "name":id, "children":[], "tags":[], "modificationTime":1}));
    let tree = json!({"folders":folders,"tagsGroups":[],"modificationTime":1}).to_string();
    fs::write(root.join("metadata.json"), &tree).unwrap();
    let write = |stamp, rating, tags: &[&str], folders: &[&str]| {
        let meta = json!({
            "id":"ITEMAAAAAAAA1", "name":"alpha", "ext":"jpg", "size":8,
            "width":2, "height":4, "btime":1, "mtime":stamp, "lastModified":stamp,
            "tags":tags, "folders":folders, "star":rating, "annotation":"remote",
            "url":format!("https://example.org/{stamp}")
        })
        .to_string();
        fs::write(info.join("metadata.json"), &meta).unwrap();
        fs::write(
            root.join("mtime.json"),
            json!({"ITEMAAAAAAAA1":stamp,"all":1}).to_string(),
        )
        .unwrap();
        meta
    };
    write(1000, 1, &["removed", "stale"], &["F1", "F3"]);
    {
        let db = PhoenixDb::open(&path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO schema_meta(key,value) VALUES ('library_root',?1)",
                [root.to_str().unwrap()],
            )
            .unwrap();
    }
    adopt(&path, &root).unwrap();
    let db = PhoenixDb::open(&path).unwrap();
    let conn = db.conn();
    conn.execute_batch(
        "UPDATE items SET name='local', annotation=NULL, favourite=1 WHERE id=1;
         DELETE FROM item_tags WHERE tag_id=(SELECT id FROM tags WHERE name='removed');
         INSERT INTO tags(name) VALUES ('mine'), ('pending'), ('collision');
         INSERT INTO item_tags(item_id,tag_id,suggested,source,updated_at_ms,confidence_bps)
           SELECT 1,id,name!='mine',CASE name WHEN 'mine' THEN 'user' ELSE 'ai:test' END,42,8300
           FROM tags WHERE name IN ('mine','pending','collision');
         DELETE FROM item_folders WHERE folder_id=(SELECT id FROM folders WHERE eagle_id='F1');
         INSERT INTO folders(name,sort_order) VALUES ('Local',0);
         INSERT INTO item_folders(item_id,folder_id,position)
           SELECT 1,id,71 FROM folders WHERE eagle_id='F2' OR name='Local';
         CREATE TRIGGER fail_adoption BEFORE INSERT ON item_tags
           BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .unwrap();
    let read = || db.get_item(ItemId(1)).unwrap().unwrap();
    let collision = phoenix_core::TagId(
        conn.query_row("SELECT id FROM tags WHERE name='collision'", [], |r| {
            r.get(0)
        })
        .unwrap(),
    );
    let before = read();
    let meta = write(2000, 4, &["removed", "new", "collision"], &["F1", "F4"]);
    let err = adopt(&path, &root).unwrap_err();
    assert!(err.contains("injected failure"), "{err}");
    assert_eq!(read(), before, "failed rewrite must roll back");
    conn.execute_batch("DROP TRIGGER fail_adoption").unwrap();

    // A writer on another connection commits a tag and a folder edit while adoption is
    // starting. They must be part of the state read under the importer's write transaction.
    let writer = PhoenixDb::open(&path).unwrap();
    writer
        .conn()
        .execute_batch(
            "BEGIN IMMEDIATE;
             UPDATE items SET seen=1 WHERE id=1;
             INSERT INTO tags(name) VALUES ('raced');
             INSERT INTO item_tags(item_id,tag_id,suggested,source,updated_at_ms)
               SELECT 1,id,0,'user',43 FROM tags WHERE name='raced';
             INSERT INTO item_folders(item_id,folder_id,position)
               SELECT 1,id,72 FROM folders WHERE eagle_id='F5';",
        )
        .unwrap();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            writer.conn().execute_batch("COMMIT").unwrap();
        });
        adopt(&path, &root).unwrap();
    });
    let check = |rating, stamp, expected_tags: &[&str], expected_folders: &[&str]| {
        let item = read();
        assert!(item.favourite && item.seen);
        assert_eq!(item.name, "local");
        assert_eq!(item.annotation, None);
        assert_eq!(item.rating, rating);
        assert_eq!(item.url, Some(format!("https://example.org/{stamp}")));
        let mask: i64 = conn
            .query_row("SELECT suzaku_edited FROM items WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(mask, 1 | 4);
        let list = |sql| {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            list(
                "SELECT name FROM item_tags JOIN tags ON tags.id=tag_id WHERE item_id=1 ORDER BY name"
            ),
            expected_tags
        );
        assert_eq!(
            list(
                "SELECT name FROM item_folders JOIN folders ON folders.id=folder_id WHERE item_id=1 ORDER BY name"
            ),
            expected_folders
        );
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM item_folders WHERE item_id=1 AND position=71",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 2);
        // Eagle confirmed `collision`, which replaced the local suggestion.
        for local in before
            .tags
            .iter()
            .filter(|a| a.provenance.source != "eagle-import" && a.tag_id != collision)
        {
            assert!(
                item.tags.contains(local),
                "lost provenance or suggestion {local:?}"
            );
        }
    };
    for _ in 0..2 {
        check(
            4,
            2000,
            &["collision", "mine", "new", "pending", "raced"],
            &["F2", "F4", "F5", "Local"],
        );
        let confirmed: (bool, String) = conn
            .query_row(
                "SELECT suggested, source FROM item_tags WHERE item_id=1 AND tag_id=?1",
                [collision.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(confirmed, (false, "eagle-import".into()));
        assert_eq!(
            fs::read_to_string(info.join("metadata.json")).unwrap(),
            meta
        );
        adopt(&path, &root).unwrap();
    }
    let meta = write(3000, 2, &["removed", "later"], &["F1", "F3"]);
    adopt(&path, &root).unwrap();
    check(
        2,
        3000,
        &["later", "mine", "pending", "raced"],
        &["F2", "F3", "F5", "Local"],
    );
    assert_eq!(
        fs::read_to_string(info.join("metadata.json")).unwrap(),
        meta
    );
    assert_eq!(
        fs::read_to_string(root.join("metadata.json")).unwrap(),
        tree
    );
    assert_eq!(fs::read(&original).unwrap(), b"original");
    assert_eq!(
        original.metadata().unwrap().modified().unwrap(),
        original_time
    );

    // Sync to Eagle writes the pending local edits. Later Eagle edits to the same
    // relations must win on the next adoption, and must not be written back.
    let data = temp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let opts = phoenix_eagle::sync_back::SyncOptions {
        gate: phoenix_eagle::sync_back::GateOptions::disabled(),
        allow_eagle_newer: true,
        ..phoenix_eagle::sync_back::SyncOptions::new(&data)
    };
    let sync = || {
        phoenix_eagle::sync_back::apply(
            &path,
            &root,
            &opts,
            &mut |_| {},
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap()
        .1
    };
    assert_eq!(sync().changed_items, 1);
    let synced: serde_json::Value =
        serde_json::from_slice(&fs::read(info.join("metadata.json")).unwrap()).unwrap();
    let strings = |key: &str, value: &serde_json::Value| -> Vec<String> {
        value[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };
    let mut tags = strings("tags", &synced);
    tags.sort();
    assert_eq!(tags, ["later", "mine", "raced"]);
    let mut eagle = synced.clone();
    let stamp = synced["lastModified"].as_i64().unwrap() + 1000;
    eagle["lastModified"] = json!(stamp);
    eagle["mtime"] = json!(stamp);
    eagle["tags"] = json!(
        tags.iter()
            .filter(|t| *t != "raced")
            .chain(std::iter::once(&"removed".to_string()))
            .collect::<Vec<_>>()
    );
    let mut eagle_folders: Vec<String> = strings("folders", &synced)
        .into_iter()
        .filter(|f| f != "F2")
        .collect();
    eagle_folders.push("F1".into());
    eagle["folders"] = json!(eagle_folders);
    let edited = eagle.to_string();
    fs::write(info.join("metadata.json"), &edited).unwrap();
    fs::write(
        root.join("mtime.json"),
        json!({"ITEMAAAAAAAA1":stamp,"all":1}).to_string(),
    )
    .unwrap();
    adopt(&path, &root).unwrap();
    let list = |sql| {
        conn.prepare(sql)
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        list(
            "SELECT name FROM item_tags JOIN tags ON tags.id=tag_id WHERE item_id=1 ORDER BY name"
        ),
        ["later", "mine", "pending", "removed"]
    );
    assert_eq!(
        list(
            "SELECT name FROM item_folders JOIN folders ON folders.id=folder_id WHERE item_id=1 ORDER BY name"
        ),
        ["F1", "F3", "F5", "Local"]
    );
    let queued: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM eagle_dirty WHERE item_id=1)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!queued, "the adoption rewrite must not queue the item");
    assert_eq!(sync().changed_items, 0, "nothing to write back");
    assert_eq!(
        fs::read_to_string(info.join("metadata.json")).unwrap(),
        edited
    );
}
