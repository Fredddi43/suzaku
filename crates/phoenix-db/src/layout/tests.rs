use super::*;
use crate::PhoenixDb;
use std::path::Path;

/// A library root with an Eagle-ish layout and an old-style data dir holding a database with one
/// item, an uploads folder and the two indexes.
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    user: PathBuf,
    old_db: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("Lib.library");
    std::fs::create_dir_all(root.join("images")).unwrap();
    std::fs::write(root.join("metadata.json"), b"{}").unwrap();
    let user = tmp.path().join("user");
    std::fs::create_dir_all(user.join("uploads/SZAAAAAAAAAAA.info")).unwrap();
    std::fs::write(user.join("uploads/SZAAAAAAAAAAA.info/a.png"), b"pixels").unwrap();
    std::fs::write(user.join("thumb_paths.idx"), b"idx").unwrap();
    std::fs::write(user.join("folder_covers.idx"), b"cov").unwrap();
    std::fs::write(user.join("desktop_settings.json"), b"{}").unwrap();
    let old_db = user.join("suzaku.db");
    {
        let db = PhoenixDb::open(&old_db).unwrap();
        db.conn()
            .execute(
                "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                [root.to_string_lossy().as_ref()],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                 VALUES (1, 'SZAAAAAAAAAAA', 'a', 'png', 'image', 1, 1, '')",
                [],
            )
            .unwrap();
    }
    Fixture {
        _tmp: tmp,
        root,
        user,
        old_db,
    }
}

fn quiet(_: &str) {}

fn item_count(db: &Path) -> i64 {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_database_without_a_library_or_a_manifest_keeps_the_legacy_layout() {
    let f = fixture();
    let legacy = resolve(&f.old_db, Some(&f.user));
    assert!(!legacy.portable);
    assert_eq!(legacy.data_dir, f.user);
    assert_eq!(legacy.library_root.as_deref(), Some(f.root.as_path()));
    let plain = f.user.join("plain.db");
    drop(PhoenixDb::open(&plain).unwrap());
    assert_eq!(resolve(&plain, Some(&f.user)).data_dir, f.user);
}

#[test]
fn migration_moves_library_data_into_the_library_and_keeps_a_backup() {
    let f = fixture();
    let (layout, report) = prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet).unwrap();
    let report = report.expect("migrated");
    let data = f.root.join("suzaku");
    assert_eq!(layout.data_dir, data);
    assert!(layout.portable && layout.db_in_library);
    assert_eq!(layout.db_path, data.join("suzaku.db"));
    assert_eq!(item_count(&layout.db_path), 1);
    assert_eq!(
        std::fs::read(data.join("uploads/SZAAAAAAAAAAA.info/a.png")).unwrap(),
        b"pixels"
    );
    assert_eq!(std::fs::read(data.join("thumb_paths.idx")).unwrap(), b"idx");
    assert!(data.join("library.json").is_file());
    // Machine-specific files stay.
    assert!(f.user.join("desktop_settings.json").is_file());
    // The old copies were set aside, not deleted; a pointer finds the moved database.
    assert!(!f.old_db.exists() && !f.user.join("uploads").exists());
    let backup = report.backup_dir.expect("backup");
    assert!(backup.join("suzaku.db").is_file());
    assert!(backup.join("uploads/SZAAAAAAAAAAA.info/a.png").is_file());
    assert_eq!(read_moved(&f.user), Some(data.join("suzaku.db")));
    // A second launch from the old path finds the library through the pointer; nothing to do.
    let (again, report) = prepare(&f.old_db, Some(&f.user), &mut quiet).unwrap();
    assert!(report.is_none());
    assert_eq!(again.db_path, data.join("suzaku.db"));
    // Eagle's own files were not touched.
    assert_eq!(std::fs::read(f.root.join("metadata.json")).unwrap(), b"{}");
}

#[test]
fn a_database_kept_local_stays_put_and_the_rest_moves() {
    let f = fixture();
    let (layout, report) = prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    assert!(!report.unwrap().db_moved);
    assert_eq!(layout.db_path, f.old_db);
    assert!(layout.portable && !layout.db_in_library);
    assert_eq!(layout.data_dir, f.root.join("suzaku"));
    assert!(f.old_db.is_file());
    assert!(f.root.join("suzaku/uploads").is_dir());
    assert!(!f.root.join("suzaku/suzaku.db").exists());
    assert_eq!(
        library_storage(&f.user, &f.root).unwrap().db_dir,
        Some(f.user.clone())
    );
}

#[test]
fn an_interrupted_migration_runs_again_and_finishes() {
    let f = fixture();
    // Interrupted mid-copy: a stray .part and one half-written file in the new folder.
    let data = f.root.join("suzaku");
    std::fs::create_dir_all(data.join("uploads/SZAAAAAAAAAAA.info")).unwrap();
    std::fs::write(data.join("uploads/SZAAAAAAAAAAA.info/a.png.part"), b"pix").unwrap();
    std::fs::write(data.join("thumb_paths.idx"), b"corrupt").unwrap();
    assert!(read_manifest(&f.root).is_none(), "no commit yet");
    let (layout, _) = prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet).unwrap();
    assert_eq!(std::fs::read(data.join("thumb_paths.idx")).unwrap(), b"idx");
    assert_eq!(item_count(&layout.db_path), 1);

    // Interrupted after the commit point (manifest written, old files not yet set aside): the
    // stale old path resolves to the new database, leaving the source intact as a backup.
    let g = fixture();
    let data = g.root.join("suzaku");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::copy(&g.old_db, data.join("suzaku.db")).unwrap();
    write_manifest(&g.root, "migration").unwrap();
    let (layout, _) = prepare(&g.old_db, Some(&g.user), &mut quiet).unwrap();
    assert_eq!(layout.db_path, data.join("suzaku.db"));
    assert!(g.old_db.is_file());
    assert!(PhoenixDb::open(&g.old_db).is_err());
    assert!(inspect(&g.old_db, Some(&g.user)).is_err());
    assert!(g.user.join("uploads/SZAAAAAAAAAAA.info/a.png").is_file());
}

#[test]
fn a_running_daemon_or_open_connection_stops_the_migration_and_changes_nothing() {
    let f = fixture();
    let daemon = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(f.user.join("suzakud.lock"))
        .unwrap();
    daemon.lock().unwrap();
    let err = prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet).unwrap_err();
    assert!(matches!(err, LayoutError::Busy(_)), "{err}");
    assert!(err.to_string().contains("background server"));
    assert!(f.old_db.is_file() && !f.root.join("suzaku").exists());
    drop(daemon);

    // An open reader with an unfinished read keeps the checkpoint from truncating the WAL.
    let writer = PhoenixDb::open(&f.old_db).unwrap();
    writer
        .conn()
        .execute("UPDATE items SET name = 'b' WHERE id = 1", [])
        .unwrap();
    let reader = rusqlite::Connection::open(&f.old_db).unwrap();
    reader.execute_batch("BEGIN; SELECT * FROM items;").unwrap();
    writer
        .conn()
        .execute("UPDATE items SET name = 'c' WHERE id = 1", [])
        .unwrap();
    let err = prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet).unwrap_err();
    assert!(matches!(err, LayoutError::Busy(_)), "{err}");
    assert!(read_manifest(&f.root).is_none());
}

#[test]
fn the_database_moves_between_the_library_and_a_local_disk() {
    let f = fixture();
    prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet).unwrap();
    let local = f.user.join("local-db");
    set_pending_db_location(&f.user, &f.root, Some(local.clone())).unwrap();
    let live = f.root.join("suzaku/suzaku.db");
    let (layout, report) = prepare(&live, Some(&f.user), &mut quiet).unwrap();
    let report = report.expect("moved");
    assert_eq!(layout.db_path, local.join("suzaku.db"));
    assert!(!layout.db_in_library && layout.portable);
    assert!(report.backup_dir.unwrap().join("suzaku.db").is_file());
    assert_eq!(item_count(&layout.db_path), 1);
    assert_eq!(
        library_storage(&f.user, &f.root).unwrap().pending_db_dir,
        None
    );
    // The old path still finds it.
    let (via_old, _) = prepare(&live, Some(&f.user), &mut quiet).unwrap();
    assert_eq!(via_old.db_path, local.join("suzaku.db"));
    // And back into the library.
    set_pending_db_location(&f.user, &f.root, None).unwrap();
    let (back, _) = prepare(&layout.db_path, Some(&f.user), &mut quiet).unwrap();
    assert_eq!(back.db_path, live);
    assert!(back.db_in_library);
}

#[test]
fn a_snapshot_is_consistent_atomic_and_restores_a_missing_database() {
    let f = fixture();
    prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    let data = f.root.join("suzaku");
    let snap = data.join(SNAPSHOT_FILE);
    assert!(
        snapshot_is_stale(&f.old_db, &snap, std::time::Duration::ZERO),
        "missing = stale"
    );
    write_snapshot(&f.old_db, &snap).unwrap();
    assert_eq!(item_count(&snap), 1);
    assert!(
        std::fs::read_dir(&data)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains(".tmp"))
    );
    // A second machine explicitly chooses the portable snapshot.
    let other_user = f.user.join("other-machine");
    let offer = snapshot_offer(&data.join(DB_FILE), Some(&other_user))
        .unwrap()
        .unwrap();
    restore_snapshot(&offer, Some(&other_user)).unwrap();
    let restored = existing_library_db(&f.root, Some(&other_user))
        .unwrap()
        .unwrap();
    assert_eq!(restored, data.join("suzaku.db"));
    assert_eq!(item_count(&restored), 1);
}

#[test]
fn uploads_may_live_in_the_library_data_folder_but_nowhere_else_inside_the_library() {
    let f = fixture();
    std::fs::create_dir_all(f.root.join("suzaku")).unwrap();
    assert!(uploads_allowed(
        &f.root.join("suzaku/uploads"),
        Some(&f.root)
    ));
    assert!(!uploads_allowed(&f.root.join("uploads"), Some(&f.root)));
    assert!(!uploads_allowed(
        &f.root.join("images/uploads"),
        Some(&f.root)
    ));
    assert!(uploads_allowed(&f.user.join("uploads"), Some(&f.root)));
    assert!(uploads_allowed(&f.root.join("uploads"), None));
}

#[test]
fn drive_info_answers_for_any_existing_path() {
    let f = fixture();
    let info = drive_info(&f.root.join("not/yet/created"));
    assert!(!info.detail.is_empty());
    assert!(recommends_local_database(DriveKind::Rotational));
    assert!(recommends_local_database(DriveKind::Removable));
    assert!(!recommends_local_database(DriveKind::Internal));
    assert!(recommends_local_database(DriveKind::Unknown));
}

#[test]
fn the_per_user_directories_are_named_for_suzaku_and_the_legacy_phoenix_layout() {
    if let Some((current, legacy)) = user_dir_candidates() {
        let name = |p: &Path| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(str::to_ascii_lowercase)
        };
        assert_eq!(name(&current).as_deref(), Some("suzaku"));
        assert_eq!(name(&legacy).as_deref(), Some("phoenix"));
    }
}

#[test]
fn a_moved_library_is_found_from_the_old_default_directory() {
    let f = fixture();
    prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet).unwrap();
    assert_eq!(read_moved(&f.user), Some(f.root.join("suzaku/suzaku.db")));
    // A pointer to a database that is not reachable (unplugged drive) is an error, never a
    // fresh empty library at the old path.
    std::fs::rename(&f.root, f.root.with_extension("away")).unwrap();
    let err = prepare(&f.old_db, Some(&f.user), &mut quiet).unwrap_err();
    assert!(matches!(err, LayoutError::Unreachable(_)), "{err}");
}

#[test]
fn an_unplugged_local_library_never_falls_back_to_the_machine_upload_folder() {
    let f = fixture();
    prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    std::fs::rename(&f.root, f.root.with_extension("unplugged")).unwrap();
    assert!(matches!(
        prepare(&f.old_db, Some(&f.user), &mut quiet),
        Err(LayoutError::Unreachable(_))
    ));
    assert!(!f.user.join("uploads").exists());
    assert!(f.old_db.is_file());
}

#[test]
fn an_idle_window_prevents_a_move_until_it_closes() {
    let f = fixture();
    let idle = PhoenixDb::open(&f.old_db).unwrap();
    assert!(matches!(
        prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet),
        Err(LayoutError::Busy(_))
    ));
    assert!(f.old_db.is_file());
    drop(idle);
    let (layout, _) = prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet).unwrap();
    assert_eq!(item_count(&layout.db_path), 1);
    assert!(
        PhoenixDb::open(&f.old_db).is_err(),
        "old paths must not create a second catalog"
    );
    assert!(!f.old_db.exists());
}

#[test]
fn a_different_destination_database_or_journal_is_never_overwritten() {
    let f = fixture();
    let data = f.root.join("suzaku");
    std::fs::create_dir(&data).unwrap();
    for name in [
        "suzaku.db",
        "suzaku.db-wal",
        "suzaku.db-shm",
        "suzaku.db-journal",
    ] {
        let dest = data.join(name);
        std::fs::write(&dest, b"unrelated").unwrap();
        assert!(
            prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet).is_err(),
            "{name}"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"unrelated");
        assert!(f.old_db.exists());
        assert!(!data.join(MANIFEST_FILE).exists());
        std::fs::remove_file(dest).unwrap();
    }
}

#[test]
fn a_corrupt_or_unknown_manifest_does_not_start_a_second_migration() {
    let f = fixture();
    let data = f.root.join("suzaku");
    std::fs::create_dir(&data).unwrap();
    for content in ["broken json", r#"{"version":2}"#] {
        std::fs::write(data.join(MANIFEST_FILE), content).unwrap();
        assert!(prepare(&f.old_db, Some(&f.user), &mut quiet).is_err());
        assert!(f.user.join("uploads").is_dir());
        assert_eq!(
            std::fs::read_to_string(data.join(MANIFEST_FILE)).unwrap(),
            content
        );
    }
}

#[cfg(unix)]
#[test]
fn migration_cannot_copy_through_a_link_in_the_destination() {
    use std::os::unix::fs::symlink;
    for name in [
        "suzaku",
        "suzaku/uploads",
        "suzaku/uploads/SZAAAAAAAAAAA.info",
    ] {
        let f = fixture();
        let link = f.root.join(name);
        let other = f.user.join("outside");
        std::fs::create_dir(&other).unwrap();
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&other, &link).unwrap();
        assert!(prepare_with(&f.old_db, Some(&f.user), Some(true), &mut quiet).is_err());
        assert_eq!(std::fs::read_dir(other).unwrap().count(), 0);
        assert!(f.user.join("uploads/SZAAAAAAAAAAA.info/a.png").is_file());
    }
}

#[test]
fn opening_a_portable_copy_rebinds_only_that_copy_and_keeps_phone_scripts() {
    let f = fixture();
    std::fs::create_dir(f.user.join("funscripts")).unwrap();
    std::fs::write(f.user.join("funscripts/1.funscript"), b"script").unwrap();
    let (local, _) = prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    assert_eq!(
        std::fs::read(local.data_dir.join("funscripts/1.funscript")).unwrap(),
        b"script"
    );
    write_snapshot(&local.db_path, &local.snapshot_path()).unwrap();
    let copied = f.root.with_extension("other");
    std::fs::create_dir_all(copied.join("images")).unwrap();
    std::fs::create_dir(copied.join("suzaku")).unwrap();
    std::fs::write(copied.join("metadata.json"), b"{}").unwrap();
    for name in [MANIFEST_FILE, SNAPSHOT_FILE] {
        std::fs::copy(local.data_dir.join(name), copied.join("suzaku").join(name)).unwrap();
    }
    let offer = snapshot_offer(&library_data_dir(&copied).join(DB_FILE), Some(&f.user))
        .unwrap()
        .unwrap();
    restore_snapshot(&offer, Some(&f.user)).unwrap();
    let path = existing_library_db(&copied, Some(&f.user))
        .unwrap()
        .unwrap();
    assert_eq!(read_library_root(&path), Some(copied));
    assert_eq!(read_library_root(&local.db_path), Some(f.root));
    assert_eq!(item_count(&path), 1);
}

#[test]
fn snapshot_age_is_measured_from_the_copy_even_if_the_only_edit_was_soon_after() {
    let f = fixture();
    let snap = f.user.join(SNAPSHOT_FILE);
    write_snapshot(&f.old_db, &snap).unwrap();
    let base = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let touch = |p: &Path, offset| {
        std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(base + std::time::Duration::from_secs(offset))
            .unwrap();
    };
    touch(&snap, 0);
    touch(&f.old_db, 5);
    assert!(snapshot_is_stale(
        &f.old_db,
        &snap,
        std::time::Duration::from_secs(60)
    ));
    assert!(!snapshot_is_stale(
        &f.old_db,
        &snap,
        std::time::Duration::from_secs(7200)
    ));
}

#[test]
fn a_configured_missing_database_does_not_restore_a_stale_snapshot() {
    let f = fixture();
    let (local, _) = prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    write_snapshot(&local.db_path, &local.snapshot_path()).unwrap();
    let offline = f.user.join("offline.db");
    std::fs::rename(&f.old_db, &offline).unwrap();
    assert!(database_known(&f.old_db));
    assert!(matches!(
        existing_library_db(&f.root, Some(&f.user)),
        Err(LayoutError::Unreachable(_))
    ));
    for path in [&f.old_db, &local.data_dir.join(DB_FILE)] {
        assert!(matches!(
            prepare(path, Some(&f.user), &mut quiet),
            Err(LayoutError::Unreachable(_))
        ));
        assert!(!path.exists());
    }
    assert_eq!(item_count(&offline), 1);
}

#[test]
fn a_damaged_location_file_never_selects_another_catalog() {
    let f = fixture();
    let (local, _) = prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    write_snapshot(&local.db_path, &local.snapshot_path()).unwrap();
    for bytes in [
        b"broken".as_slice(),
        br#"{"libraries":{"some-root":{"db_dir":"relative","db_file":"../suzaku.db"}}}"#,
    ] {
        std::fs::write(f.user.join(STORAGE_CONFIG_FILE), bytes).unwrap();
        assert!(existing_library_db(&f.root, Some(&f.user)).is_err());
        assert!(prepare(&f.old_db, Some(&f.user), &mut quiet).is_err());
        assert!(set_pending_db_location(&f.user, &f.root, None).is_err());
        assert_eq!(
            std::fs::read(f.user.join(STORAGE_CONFIG_FILE)).unwrap(),
            bytes
        );
        assert!(!local.data_dir.join(DB_FILE).exists());
    }
}

#[test]
fn invalid_move_records_do_not_create_a_new_catalog_or_move_other_data() {
    let f = fixture();
    let extra = f.user.join("disconnected");
    std::fs::create_dir(&extra).unwrap();
    let db = extra.join(DB_FILE);
    for value in [
        String::from("not json"),
        String::from(r#"{"db_path":"../suzaku.db"}"#),
        serde_json::json!({"db_path":f.old_db}).to_string(),
    ] {
        std::fs::write(extra.join(MOVED_FILE), value).unwrap();
        assert!(database_known(&db));
        assert!(prepare(&db, Some(&f.user), &mut quiet).is_err());
        assert!(PhoenixDb::open(&db).is_err());
        assert!(!db.exists());
        assert!(f.old_db.is_file());
        assert!(f.user.join("uploads").is_dir());
        assert!(!f.root.join(DATA_DIR_NAME).exists());
    }
}

#[test]
fn migrated_legacy_and_lowercase_user_directories_follow_only_their_own_pointer() {
    for (name, dbname) in [("phoenix", "phoenix.db"), ("suzaku", DB_FILE)] {
        let f = fixture();
        let renamed = f.user.with_file_name(name);
        std::fs::rename(&f.user, &renamed).unwrap();
        let db = renamed.join(dbname);
        if dbname != DB_FILE {
            std::fs::rename(renamed.join(DB_FILE), &db).unwrap();
        }
        prepare_with(&db, Some(&renamed), Some(true), &mut quiet).unwrap();
        assert!(database_known(&db));
        assert!(!database_known(&renamed.join("scratch.db")));
        let (current, _) = prepare(&db, Some(&renamed), &mut quiet).unwrap();
        assert_eq!(current.db_path, library_data_dir(&f.root).join(DB_FILE));
        assert!(!db.exists());
    }
}

#[test]
fn an_interrupted_phone_upload_follows_the_library_and_keeps_its_backup() {
    let f = fixture();
    std::fs::create_dir(f.user.join("staging")).unwrap();
    std::fs::write(f.user.join("staging/pass.part"), b"prefix").unwrap();
    let (layout, report) = prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    let old = report.unwrap().backup_dir.unwrap();
    for dir in [&layout.data_dir, &old] {
        assert_eq!(
            std::fs::read(dir.join("staging/pass.part")).unwrap(),
            b"prefix"
        );
    }
}

#[test]
fn a_snapshot_with_a_journal_cannot_be_replaced_or_promoted() {
    let f = fixture();
    let (local, _) = prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    let snapshot = local.snapshot_path();
    write_snapshot(&local.db_path, &snapshot).unwrap();
    let journal = local.data_dir.join("suzaku.snapshot.db-wal");
    std::fs::write(&journal, b"stale").unwrap();
    assert!(write_snapshot(&local.db_path, &snapshot).is_err());
    assert!(existing_library_db(&f.root, None).is_err());
    assert!(!local.data_dir.join(DB_FILE).exists());
    assert_eq!(std::fs::read(journal).unwrap(), b"stale");
}

#[test]
fn inspection_follows_moves_but_never_reactivates_a_backup_or_applies_pending_moves() {
    let f = fixture();
    let user = Some(f.user.as_path());
    assert!(!inspect(&f.old_db, user).unwrap().portable);
    assert!(!f.root.join(DATA_DIR_NAME).exists());
    let (live, report) = prepare_with(&f.old_db, user, Some(true), &mut quiet).unwrap();
    let backup = report.unwrap().backup_dir.unwrap().join(DB_FILE);
    let next = f.user.join("later");
    set_pending_db_location(&f.user, &f.root, Some(next.clone())).unwrap();
    assert_eq!(inspect(&f.old_db, user).unwrap(), live);
    assert_eq!(inspect(&live.db_path, user).unwrap(), live);
    assert!(
        inspect(&backup, user)
            .unwrap_err()
            .to_string()
            .contains("active catalog")
    );
    assert!(!next.exists());
    assert!(
        library_storage(&f.user, &f.root)
            .unwrap()
            .pending_db_dir
            .is_some()
    );
    assert!(!f.old_db.exists());
}

#[test]
fn inspection_neither_restores_nor_rebinds_portable_copies() {
    let f = fixture();
    let (layout, _) = prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    write_snapshot(&layout.db_path, &layout.snapshot_path()).unwrap();
    let portable = layout.data_dir.join(DB_FILE);
    assert!(inspect(&portable, None).is_err());
    assert!(!portable.exists());
    assert_eq!(inspect(&portable, Some(&f.user)).unwrap(), layout);
    std::fs::copy(layout.snapshot_path(), &portable).unwrap();
    assert!(inspect(&portable, Some(&f.user)).is_err());
    let moved = f.root.with_file_name("Elsewhere.library");
    std::fs::rename(&f.root, &moved).unwrap();
    let moved_db = library_data_dir(&moved).join(DB_FILE);
    assert!(inspect(&moved_db, None).is_err());
    assert_eq!(read_library_root(&moved_db), Some(f.root));
}

#[test]
fn unreadable_catalog_cannot_fall_back_to_a_legacy_layout() {
    let f = fixture();
    std::fs::write(&f.old_db, b"unreadable catalog").unwrap();
    assert!(inspect(&f.old_db, Some(&f.user)).is_err());
    assert!(prepare(&f.old_db, Some(&f.user), &mut quiet).is_err());
    assert!(!f.root.join(DATA_DIR_NAME).exists());
}

#[test]
fn a_recreated_file_never_hides_a_move_or_accepts_edits() {
    let f = fixture();
    let user = Some(f.user.as_path());
    let (live, _) = prepare_with(&f.old_db, user, Some(true), &mut quiet).unwrap();
    // A previous build could recreate an unlinked, empty database after migration.
    let scratch = f.user.join("scratch.db");
    drop(PhoenixDb::open(&scratch).unwrap());
    std::fs::rename(scratch, &f.old_db).unwrap();
    assert_eq!(prepare(&f.old_db, user, &mut quiet).unwrap().0, live);
    assert_eq!(inspect(&f.old_db, user).unwrap(), live);
    assert!(PhoenixDb::open(&f.old_db).is_err());
    assert!(PhoenixDb::open_reader(&f.old_db).is_err());
    assert_eq!(item_count(&f.old_db), 0);
    assert_eq!(item_count(&live.db_path), 1);
    std::fs::rename(&f.root, f.root.with_extension("away")).unwrap();
    assert!(prepare(&f.old_db, user, &mut quiet).is_err());
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn mixed_case_managed_names_cannot_hide_moves_or_open_snapshots_for_writing() {
    let f = fixture();
    let user = Some(f.user.as_path());
    let (live, _) = prepare_with(&f.old_db, user, Some(true), &mut quiet).unwrap();
    let old = f.user.join("SuZaKu.DB");
    assert!(PhoenixDb::open(&old).is_err());
    assert!(!old.exists());
    assert_eq!(inspect(&old, user).unwrap(), live);
    assert!(PhoenixDb::open(f.user.join("Suzaku.Snapshot.DB")).is_err());
    assert_eq!(
        migrate::portable_root(&f.root.join("Suzaku/Suzaku.DB")),
        Some(f.root.as_path())
    );
}

#[test]
fn returning_to_a_previous_database_location_retires_its_old_move_record() {
    let f = fixture();
    let user = Some(f.user.as_path());
    let (library, _) = prepare_with(&f.old_db, user, Some(true), &mut quiet).unwrap();
    let mut active = library.db_path.clone();
    for dir in [Some(f.user.clone()), None, Some(f.user.clone()), None] {
        set_pending_db_location(&f.user, &f.root, dir).unwrap();
        active = prepare(&active, user, &mut quiet).unwrap().0.db_path;
        assert_eq!(checked_moved_target(&active).unwrap(), None);
        drop(PhoenixDb::open(&active).unwrap());
        assert_eq!(inspect(&f.old_db, user).unwrap().db_path, active);
        assert_eq!(
            prepare(&library.db_path, user, &mut quiet)
                .unwrap()
                .0
                .db_path,
            active
        );
    }
}

#[test]
fn an_empty_mount_point_does_not_start_another_migration() {
    let f = fixture();
    let user = Some(f.user.as_path());
    prepare_with(&f.old_db, user, Some(false), &mut quiet).unwrap();
    std::fs::rename(&f.root, f.root.with_extension("away")).unwrap();
    std::fs::create_dir(&f.root).unwrap();
    assert!(prepare(&f.old_db, user, &mut quiet).is_err());
    assert!(inspect(&f.old_db, user).is_err());
    assert!(!library_data_dir(&f.root).exists());
    assert_eq!(item_count(&f.old_db), 1);
}

#[test]
fn a_direct_portable_path_does_not_create_a_blank_library_on_an_empty_mount() {
    let f = fixture();
    let user = Some(f.user.as_path());
    let (live, _) = prepare_with(&f.old_db, user, Some(true), &mut quiet).unwrap();
    let away = f.root.with_extension("away");
    std::fs::rename(&f.root, &away).unwrap();
    // An explicit --db or recent-library entry can bypass the old move record.
    assert!(matches!(
        prepare(&live.db_path, user, &mut quiet),
        Err(LayoutError::Unreachable(_))
    ));
    std::fs::create_dir_all(&live.data_dir).unwrap();
    assert!(matches!(
        prepare(&live.db_path, user, &mut quiet),
        Err(LayoutError::Unreachable(_))
    ));
    assert!(PhoenixDb::open(&live.db_path).is_err());
    assert!(!live.db_path.exists());
    assert_eq!(item_count(&library_data_dir(&away).join(DB_FILE)), 1);
}

#[test]
fn windows_storage_keys_survive_a_disconnected_drive_or_share() {
    let drive = r"\\?\e:\my photos.library";
    assert_eq!(windows_key(r"E:/My Photos.library/"), drive);
    assert_eq!(windows_key(drive), drive);
    let share = r"\\?\unc\home\photos\日.library";
    assert_eq!(windows_key(r"\\HOME\Photos\日.library"), share);
    assert_eq!(windows_key(r"\\?\UNC\home\photos\日.library"), share);
    assert_ne!(
        windows_key(r"E:\My Photos.library"),
        windows_key(r"F:\My Photos.library")
    );
}

#[test]
fn portable_restore_requires_a_choice_and_cannot_fork_the_live_catalog() {
    let f = fixture();
    let user = Some(f.user.as_path());
    let (local, _) = prepare_with(&f.old_db, user, Some(false), &mut quiet).unwrap();
    let other = f.user.join("other");
    let incoming = Some(other.as_path());
    let dest = local.data_dir.join(DB_FILE);
    let snapshot = local.snapshot_path();
    write_snapshot(&local.db_path, &snapshot).unwrap();
    assert!(snapshot_offer(&dest, user).unwrap().is_none());
    assert!(PhoenixDb::open(&snapshot).is_err());
    assert!(PhoenixDb::open(&dest).is_err());
    assert!(prepare(&dest, incoming, &mut quiet).is_err());
    assert!(!dest.exists());
    let offer = snapshot_offer(&dest, incoming).unwrap().unwrap();
    let live = PhoenixDb::open(&local.db_path).unwrap();
    assert!(matches!(
        restore_snapshot(&offer, incoming),
        Err(LayoutError::Busy(_))
    ));
    assert!(!dest.exists());
    drop(live);
    restore_snapshot(&offer, incoming).unwrap();
    assert!(restore_snapshot(&offer, incoming).is_err());
    let db = PhoenixDb::open(&dest).unwrap();
    db.conn()
        .execute("UPDATE items SET name='second machine'", [])
        .unwrap();
    drop(db);
    let before = std::fs::read(&snapshot).unwrap();
    // The previous machine cannot reopen or publish over the promoted copy.
    assert!(prepare(&local.db_path, user, &mut quiet).is_err());
    assert!(inspect(&local.db_path, user).is_err());
    assert!(existing_library_db(&f.root, user).is_err());
    assert!(PhoenixDb::open(&local.db_path).is_err());
    assert!(write_snapshot(&local.db_path, &snapshot).is_err());
    assert_eq!(std::fs::read(&snapshot).unwrap(), before);

    // Even when the second machine moves its live DB off the library drive.
    set_pending_db_location(&other, &f.root, Some(other.join("db"))).unwrap();
    let (second, _) = prepare(&dest, incoming, &mut quiet).unwrap();
    assert!(!dest.exists());
    assert!(prepare(&local.db_path, user, &mut quiet).is_err());
    assert!(write_snapshot(&local.db_path, &snapshot).is_err());
    assert!(snapshot_offer(&dest, None).is_err(), "obsolete snapshot");
    // The previous owner's recent snapshot is unusable. The new owner's
    // first scheduled check must run even during the usual cooldown.
    let schedule = SnapshotSchedule::claim(&second).unwrap().unwrap();
    assert!(schedule.run_if_due().unwrap());
    assert!(!schedule.run_if_due().unwrap());
    let next_offer = snapshot_offer(&dest, None).unwrap().unwrap();
    restore_snapshot(&next_offer, None).unwrap();
    let db = PhoenixDb::open(&dest).unwrap();
    assert_eq!(
        db.conn()
            .query_row("SELECT name FROM items", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "second machine"
    );
    assert!(PhoenixDb::open(&second.db_path).is_err());
}

#[test]
fn a_changed_snapshot_invalidates_the_previous_restore_choice() {
    let f = fixture();
    let (local, _) = prepare_with(&f.old_db, Some(&f.user), Some(false), &mut quiet).unwrap();
    let snap = local.snapshot_path();
    let dest = local.data_dir.join(DB_FILE);
    write_snapshot(&f.old_db, &snap).unwrap();
    let offer = snapshot_offer(&dest, None).unwrap().unwrap();
    let stamp = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::OpenOptions::new()
        .write(true)
        .open(snap)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    assert!(restore_snapshot(&offer, None).is_err());
    assert!(!dest.exists());
    let next = snapshot_offer(&dest, None).unwrap().unwrap();
    assert!(next.description().contains("2 hours"));
    assert!(
        restore_snapshot(&next, Some(&f.user)).is_err(),
        "local DB takes precedence"
    );
    assert!(!dest.exists());
}

#[test]
fn linking_again_cannot_switch_a_managed_library_to_another_catalog() {
    let f = fixture();
    let user = Some(f.user.as_path());
    let (local, _) = prepare_with(&f.old_db, user, Some(false), &mut quiet).unwrap();
    let scratch = f.user.join("scratch.db");
    assert!(check_link_target(&scratch, &f.root, user).is_err());
    assert!(!scratch.exists());
    std::fs::copy(&local.db_path, &scratch).unwrap();
    assert!(link_library(&scratch, &f.root, user).is_err());
    assert!(check_link_target(&local.db_path, &f.root.with_extension("other"), user).is_err());
    link_library(&local.db_path, &f.root, user).unwrap();
    assert_eq!(inspect(&local.db_path, user).unwrap(), local);
}
