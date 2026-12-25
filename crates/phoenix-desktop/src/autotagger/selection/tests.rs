use super::*;
use crate::autotagger::{self, Run, Scope};
use crate::plugin_jobs::{JobManager, JobSpec, JobState};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

fn catalog(root: &Path) -> PathBuf {
    let path = root.join("catalog.db");
    let db = PhoenixDb::open(&path).unwrap();
    db.conn()
        .execute(
            "INSERT OR REPLACE INTO schema_meta(key,value) VALUES ('library_root',?1)",
            [root.to_str().unwrap()],
        )
        .unwrap();
    db.conn().execute_batch(
        "INSERT INTO items(id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, trashed_at_ms)
         VALUES (1,'IMG-α','one','jpg','image',10,11,NULL),
                (2,'unselected','two','png','image',12,13,NULL),
                (3,'VID-123','three','mp4','video',14,15,NULL),
                (4,'deleted','four','jpg','image',16,17,18),
                (5,'bad'||char(10)||'extra','five','jpg','image',19,20,NULL),
                (6,' leading','six','jpg','image',21,22,NULL);"
    ).unwrap();
    path
}

#[test]
fn exact_ids_use_external_names_and_one_line_per_item() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = catalog(root);
    let path = root.join("selection");
    let mut file = fs::File::create(&path).unwrap();
    let cancelled = AtomicBool::new(false);
    write_ids(
        &db,
        root,
        vec![ItemId(3), ItemId(1), ItemId(3)],
        &mut file,
        &cancelled,
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "IMG-α\nVID-123\n");
}

/// Exercise Select All without paying for a real catalog, index or media.
/// The table includes only the three columns this worker reads.
#[test]
#[ignore = "two million synthetic files, run with --release --ignored --nocapture"]
fn selection_at_scale() {
    use std::time::Instant;
    const N: u32 = 2_000_000;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = root.join("catalog.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_meta(key TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE items(id INTEGER PRIMARY KEY, eagle_id TEXT, trashed_at_ms INTEGER);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO schema_meta VALUES ('library_root',?1)",
        [root.to_str().unwrap()],
    )
    .unwrap();
    conn.execute(
        "WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM s WHERE n<?1)
         INSERT INTO items SELECT n, printf('IMG-%012x',n),NULL FROM s",
        [N],
    )
    .unwrap();
    let state = crate::state::DesktopState {
        multi_selection: (1..=N).map(ItemId).collect(),
        ..Default::default()
    };
    let mut output = tempfile::tempfile_in(root).unwrap();
    let t = Instant::now();
    let ids = state.unordered_selection();
    let elapsed = t.elapsed();
    assert_eq!(ids.len(), N as usize);
    eprintln!("Capture {N} selected ids in {elapsed:?}");
    let t = Instant::now();
    write_ids(&db, root, ids, &mut output, &AtomicBool::new(false)).unwrap();
    output.sync_all().unwrap();
    eprintln!("Resolve and write {N} external ids in {:?}", t.elapsed());
    assert_eq!(output.metadata().unwrap().len(), u64::from(N) * 17);
}

#[test]
fn a_bad_selection_aborts_before_any_child_is_launched() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let db = catalog(root);
    let jobs = root.join("jobs");
    let mgr = JobManager::new(jobs.clone());
    let attempt = |ids: Vec<ItemId>, library: &Path, cancelled| {
        let cancelled = AtomicBool::new(cancelled);
        mgr.start_with_input(
            JobSpec::new("bad", "test", "bad", "never-run", vec![]),
            VARIABLE,
            &cancelled,
            |file| write_ids(&db, library, ids, file, &cancelled),
        )
        .unwrap_err()
    };
    assert!(attempt(vec![], root, false).contains("Select"));
    for id in [4, 5, 6, 7] {
        let err = attempt(vec![ItemId(1), ItemId(id)], root, false);
        assert!(err.contains("trashed") || err.contains("ID"), "{err}");
    }
    assert!(attempt(vec![ItemId(1)], &root.join("elsewhere"), false).contains("changed"));
    assert!(attempt(vec![ItemId(1)], root, true).contains("cancelled"));
    assert!(mgr.snapshot("bad").is_none());
    assert_eq!(fs::read_dir(jobs).unwrap().count(), 0);
}

#[test]
fn in_flight_preparation_stays_cancelled_after_switching_back() {
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let install = install_at(root);
    let other = Install {
        root: root.join("other"),
    };
    for (current, library, writable, cancel) in [
        (&install, Some(root), true, false),
        (&install, Some(root), false, true),
        (&install, None, true, true),
        (&install, Some(other.root.as_path()), true, true),
        (&other, Some(root), true, true),
    ] {
        let mut panel = autotagger::TaggerPanel::default();
        let (unblock, ready) = mpsc::channel();
        let (report, result) = mpsc::channel();
        panel.start_worker(
            Some((install.clone(), root.into())),
            None,
            move |cancelled| {
                ready.recv_timeout(Duration::from_secs(5)).unwrap();
                report.send(cancelled.load(Ordering::Acquire)).unwrap();
                Ok(())
            },
        );
        assert!(panel.starting());
        panel.check_pending(current, library, writable);
        panel.check_pending(&install, Some(root), true);
        unblock.send(()).unwrap();
        assert_eq!(result.recv_timeout(Duration::from_secs(5)).unwrap(), cancel);
    }
}

fn install_at(root: &Path) -> Install {
    let install = Install {
        root: root.join("Autotagger"),
    };
    let code = install.code();
    for sub in ["image", "video"] {
        fs::create_dir_all(code.join(sub)).unwrap();
        fs::create_dir_all(install.data().join(sub)).unwrap();
    }
    fs::create_dir_all(install.venv_python().parent().unwrap()).unwrap();
    fs::write(install.venv_python(), "").unwrap();
    fs::write(code.join("runner_iface.py"), "def scope_ids(): return os.environ.get('AUTOTAG_SCOPE_IDS')\ndef in_scope(item): return item['id'] in scope_ids()").unwrap();
    fs::write(code.join("runner_config.py"), "").unwrap();
    fs::write(
        code.join("image/local_pass.py"),
        "todo = [it for it in items if RI.in_scope(it)]",
    )
    .unwrap();
    fs::write(code.join("video/local_pass.py"), "").unwrap();
    fs::write(
        code.join("video/run_videos.py"),
        "todo = [it for it in items if RI.in_scope(it)]",
    )
    .unwrap();
    install
}

#[test]
fn each_pass_overrides_inherited_scope_and_limit_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let install = install_at(tmp.path());
    let build = |scope| {
        Run::Pass {
            kind: PassKind::Image,
            new: true,
            scope,
            limit: 0,
        }
        .job_spec(&install)
        .unwrap()
    };
    let new_items = build(Scope::New);
    let env: std::collections::BTreeMap<_, _> = new_items.env.iter().cloned().collect();
    assert_eq!(env["AUTOTAG_LIMIT"], "0");
    assert_eq!(env["AUTOTAG_SCOPE_DSL"], "");
    assert_eq!(env[VARIABLE], "");
    assert!(path_env(&new_items, VARIABLE).is_none());
    let selected = build(Scope::Selection {
        database: tmp.path().join("db"),
        ids: vec![ItemId(1)],
    });
    assert!(
        selected
            .env
            .iter()
            .any(|(k, v)| k == "AUTOTAG_SCOPE_DSL" && v.is_empty())
    );
    assert!(
        !selected.env.iter().any(|(k, _)| k == VARIABLE),
        "set once at launch"
    );
}

#[test]
fn both_list_consumers_must_support_selection_independently() {
    let tmp = tempfile::tempdir().unwrap();
    let install = install_at(tmp.path());
    let probe = autotagger::probe(&install);
    assert!(probe.selection_images && probe.selection_videos);
    let scoped = |kind| {
        Run::Pass {
            kind,
            new: true,
            limit: 1,
            scope: Scope::Selection {
                database: tmp.path().join("catalog.db"),
                ids: vec![ItemId(43)],
            },
        }
        .job_spec(&install)
    };
    fs::write(
        install.code().join("video/run_videos.py"),
        "# No RI.in_scope(it) yet",
    )
    .unwrap();
    assert!(scoped(PassKind::Video).unwrap_err().contains("Update"));
    let spec = scoped(PassKind::Image).unwrap();
    assert_eq!(spec.label, "Tag images: 1 selected");
    assert!(
        spec.env
            .iter()
            .any(|(k, v)| k == "AUTOTAG_LIMIT" && v == "1")
    );
    fs::write(install.code().join("runner_iface.py"), "").unwrap();
    assert!(scoped(PassKind::Image).is_err());
}

#[cfg(unix)]
#[test]
fn selected_image_and_video_passes_send_the_captured_ids_to_the_runner() {
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let database = catalog(root);
    let install = install_at(root);
    let mgr = JobManager::new(root.join("jobs"));
    let code = install.code();
    let path = std::process::Command::new("sh")
        .args(["-c", "command -v python3"])
        .output()
        .unwrap();
    fs::remove_file(install.venv_python()).unwrap();
    std::os::unix::fs::symlink(
        String::from_utf8(path.stdout).unwrap().trim(),
        install.venv_python(),
    )
    .unwrap();
    fs::write(
        code.join("runner_iface.py"),
        r#"import os
def scope_ids():
    with open(os.environ["AUTOTAG_SCOPE_IDS"], encoding="utf8") as file:
        return set(file.read().splitlines())
def in_scope(item):
    return item["id"] in scope_ids()
"#,
    )
    .unwrap();
    for (kind, id, expected) in [
        (PassKind::Image, 1, "IMG-α"),
        (PassKind::Video, 3, "VID-123"),
    ] {
        fs::write(
            code.join(kind.key()).join("local_pass.py"),
            r#"import sys, os, json
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import runner_iface as RI
assert "--new" in sys.argv and os.environ["AUTOTAG_LIMIT"] == "1"
items = [{"id": name} for name in ("IMG-α", "unselected", "VID-123")]
filtered = [it["id"] for it in items if RI.in_scope(it)]
Path(os.environ["AUTOTAG_EXPECTED_LIBRARY"], "filtered.json").write_text(json.dumps(filtered))
"#,
        )
        .unwrap();
        let run = Run::Pass {
            kind,
            new: true,
            limit: 1,
            scope: Scope::Selection {
                database: database.clone(),
                ids: vec![ItemId(id)],
            },
        };
        run.start(&mgr, &install, Some(root), None, &AtomicBool::new(false))
            .unwrap();
        let started = Instant::now();
        let snapshot = loop {
            let snapshot = mgr.snapshot(autotagger::PLUGIN_ID).unwrap();
            if !snapshot.record.state.is_active() {
                break snapshot;
            }
            assert!(started.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(
            snapshot.record.state,
            JobState::Succeeded,
            "{:?}",
            snapshot.log_tail
        );
        assert!(!path_env(&snapshot.record.spec, VARIABLE).unwrap().exists());
        let result: Vec<String> =
            serde_json::from_slice(&fs::read(root.join("filtered.json")).unwrap()).unwrap();
        assert_eq!(result, [expected]);
        assert!(autotagger::window_of(&snapshot.record).unwrap().1.selection);
    }
}

#[test]
fn unfinished_pass_without_a_saved_list_cannot_continue_as_an_unrestricted_job() {
    let tmp = tempfile::tempdir().unwrap();
    let install = install_at(tmp.path());
    let kind = PassKind::Image;
    let state = kind.state_file(&install);
    let todo = state.with_file_name("todo.json");
    fs::write(&state, "{}").unwrap();
    fs::write(&todo, "[]").unwrap();
    assert!(!autotagger::can_continue(&install, kind));
    fs::write(&state, r#"{"list":"done"}"#).unwrap();
    assert!(autotagger::can_continue(&install, kind));
    let mut history = autotagger::History::default();
    history.last.insert(
        "image".into(),
        autotagger::RunWindow {
            selection: true,
            ..Default::default()
        },
    );
    autotagger::save_history(&install, &history);
    assert!(!autotagger::can_continue(&install, kind));
}

#[test]
fn resume_checks_all_remaining_batches_and_the_original_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let install = install_at(root);
    let selection = root.join("scope");
    fs::write(&selection, "IMG-1\nIMG-2\nIMG-3\n").unwrap();
    let mut spec = JobSpec::new(
        autotagger::PLUGIN_ID,
        "image",
        "Tag images",
        "never-run",
        vec![],
    );
    spec.env = vec![
        (VARIABLE.into(), selection.to_str().unwrap().into()),
        ("AUTOTAG_LIMIT".into(), "2".into()),
        (
            "AUTOTAG_EXPECTED_LIBRARY".into(),
            root.to_str().unwrap().into(),
        ),
    ];
    let mut record = JobRecord {
        spec,
        state: JobState::Paused,
        started_ms: 1000,
        ended_ms: None,
        progress: Default::default(),
        exit_code: None,
        error: None,
        runs: 1,
    };
    let dir = install.data().join("image");
    let state =
        |v: serde_json::Value| fs::write(dir.join("local-state.json"), v.to_string()).unwrap();
    assert!(check_resume(&install, &record, None).is_err());
    assert!(check_resume(&install, &record, Some(&selection)).is_ok());
    record.progress.stage = "score".into();
    let check = || check_resume(&install, &record, Some(&selection));
    assert!(
        check().is_err(),
        "lost the checkpoint after scoring started"
    );
    state(json!({"library":root,"list":"done","part":0,"parts":2,"total":2}));
    fs::write(dir.join("todo.json"), r#"[{"id":"IMG-1","ext":"png"}]"#).unwrap();
    let next = dir.join("todo.json.1");
    assert!(check().is_err(), "the second batch is missing");
    fs::write(&next, r#"[{"id":"IMG-2"}]"#).unwrap();
    check().unwrap();
    for unexpected in ["IMG-1", "unselected"] {
        fs::write(&next, json!([{"id":unexpected}]).to_string()).unwrap();
        assert!(check().is_err());
    }
    fs::write(&next, r#"[{"id":"IMG-2"},{"id":"IMG-3"}]"#).unwrap();
    state(json!({"library":root,"list":"done","part":0,"parts":2,"total":3}));
    assert!(check().is_err(), "all selected but over the user limit");
    state(json!({"library":root,"list":"done","part":1,"parts":2,"total":2}));
    check().unwrap();
    let mut unlimited = record.clone();
    unlimited
        .spec
        .env
        .iter_mut()
        .find(|(k, _)| k == "AUTOTAG_LIMIT")
        .unwrap()
        .1 = "0".into();
    check_resume(&install, &unlimited, Some(&selection)).unwrap();
    state(json!({"library":"elsewhere","list":"done"}));
    assert!(check().is_err());
    state(json!({"library":root,"list":"done","cleanup":"already finished"}));
    assert!(
        check().is_err(),
        "a previous completed pass cannot be resumed"
    );
    record.progress.stage = "list".into();
    fs::write(dir.join("todo.json"), r#"[{"id":"unselected"}]"#).unwrap();
    state(json!({"library":root,"list":null}));
    assert!(
        check_resume(&install, &record, Some(&selection)).is_err(),
        "a null list marker still skips listing in Python"
    );
}
