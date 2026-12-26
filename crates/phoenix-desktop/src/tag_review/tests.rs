use super::*;

pub(crate) fn seed_ready(s: &mut DesktopState, id: ItemId, tag: &str) {
    let worker = Worker::start(
        s.live_library.clone().unwrap(),
        Source::Prompt,
        None,
        (0.35, 0.85),
        s.waker.clone(),
    )
    .unwrap();
    s.open_dialog(Dialog::ReviewTags);
    s.tag_review = Some(Review {
        source: Source::Prompt,
        epoch: s.actions.library_epoch,
        ids: vec![id].into(),
        offset: 0,
        rows: vec![ItemRow {
            id,
            name: "Sample.png".into(),
            thumb: None,
            tags: vec![Choice::new(tag.into(), None)],
            note: None,
        }],
        phase: Phase::Ready,
        suggested: false,
        error: None,
        worker,
    });
}

pub(crate) fn settle(state: &mut DesktopState) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while state
        .tag_review
        .as_ref()
        .is_some_and(|r| matches!(r.phase, Phase::Scanning(_) | Phase::Saving))
    {
        state.drain_auto_tag();
        assert!(std::time::Instant::now() < end, "tag review did not finish");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn library(name: &str) -> (DesktopState, std::path::PathBuf) {
    let (lib, dir) = crate::library::tests::seeded_library(name);
    let boot = lib.bootstrap().unwrap();
    let state = DesktopState::from_library(Arc::new(lib), boot);
    (state, dir)
}

fn write_sample(dir: &std::path::Path, id: u32, prompt: &str) {
    let folder = dir.join(format!("Seed.library/images/EAGLE{id:08}.info"));
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("item{id}.png"));
    image::RgbImage::from_pixel(32, 32, image::Rgb([112, 182, 233]))
        .save(&path)
        .unwrap();
    let mut png = std::fs::read(&path).unwrap();
    let field = format!("tEXtparameters\0{prompt}");
    let mut chunk = ((field.len() - 4) as u32).to_be_bytes().to_vec();
    chunk.extend(field.as_bytes());
    chunk.extend(crc32fast::hash(field.as_bytes()).to_be_bytes());
    png.splice(33..33, chunk);
    std::fs::write(path, png).unwrap();
}

fn tags(s: &DesktopState, id: u32) -> Vec<phoenix_core::TagAssignment> {
    s.live_library
        .as_ref()
        .unwrap()
        .get_item_detail(ItemId(id))
        .unwrap()
        .unwrap()
        .0
        .tags
}

#[test]
fn prompt_preview_is_separate_skips_existing_and_can_be_cancelled_or_undone_once() {
    let (mut s, dir) = library("prompt-preview");
    let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
        &mut s,
        &[crate::autotagger::PLUGIN_ID, crate::prompt_tags::PLUGIN_ID],
    );
    write_sample(
        &dir,
        3,
        "Sky, river, (trees:1.2)\nNegative prompt: fog, ugly\nSteps: 40",
    );
    write_sample(&dir, 4, "silver, Blue\nNegative prompt: text");
    let lib = s.live_library.clone().unwrap();
    let existing = lib.batch_add_tag(&[ItemId(3)], "SKY", 123).unwrap();
    crate::library::tests::install_catalog(&lib);
    s.select_single(ItemId(3));
    s.multi_selection.extend([ItemId(3), ItemId(4)]);
    s.trigger_auto_tag(&[ItemId(3)]);
    assert!(s.settings_open && s.settings_tab == SettingsTab::AutoTagging);
    assert!(
        s.tag_review.is_none(),
        "a missing model must never fall back to a prompt"
    );
    s.close_settings();
    let run = |state: &mut DesktopState| {
        crate::plugins::run_plugin_action(state, crate::prompt_tags::PLUGIN_ID, "extract-selected")
            .unwrap();
        settle(state);
    };
    run(&mut s);
    let review = s.tag_review.as_ref().unwrap();
    assert_eq!(review.rows.len(), 2);
    assert_eq!(
        review.selected().map(|a| a.name).collect::<Vec<_>>(),
        ["river", "trees", "silver", "blue"]
    );
    assert!(s.dialog == Some(Dialog::ReviewTags));
    assert!(!s.dialog_confirm(), "generic Enter cannot approve a review");
    s.close_dialog();
    s.save_reviewed_tags();
    assert!(s.tag_review.is_none());
    assert_eq!(tags(&s, 3).len(), 1);
    assert_eq!(tags(&s, 4).len(), 0);
    assert_eq!(s.undo.undo_len(), 0);
    run(&mut s);
    s.tag_review.as_mut().unwrap().rows[0].tags[1].checked = false;
    s.save_reviewed_tags();
    s.save_reviewed_tags();
    settle(&mut s);
    assert_eq!(s.undo.undo_len(), 1);
    assert_eq!(tags(&s, 3).len(), 2);
    assert_eq!(tags(&s, 4).len(), 2);
    assert_eq!(tags(&s, 3)[0].tag_id, existing);
    assert_eq!(tags(&s, 3)[0].provenance.updated_at_ms, 123);
    let added = &tags(&s, 3)[1];
    assert!(added.suggested);
    assert_eq!(added.provenance.source, "metadata:positive-prompt");
    assert_eq!(added.provenance.confidence_bps, None);
    assert!(s.tag_id_by_name("trees").is_none());
    // While the undo journal commits, the catalog deliberately returns None
    // until the writer restamps its SQLite data version.
    let journal = s.undo.journal().unwrap().clone();
    assert!(journal.flush(std::time::Duration::from_secs(10)));
    assert!(
        lib.with_fresh_catalog(|cat| {
            let slot = cat.slot_of(3).unwrap();
            cat.by_suggested_tag[&added.tag_id].contains(slot)
                && !cat
                    .by_tag
                    .get(&added.tag_id)
                    .is_some_and(|bm| bm.contains(slot))
        })
        .unwrap()
    );
    let saved = tags(&s, 4);
    assert!(s.undo_last_edit());
    assert_eq!(tags(&s, 3).len(), 1);
    assert!(tags(&s, 4).is_empty());
    assert!(journal.flush(std::time::Duration::from_secs(10)));
    drop(journal);
    assert!(
        lib.with_fresh_catalog(|cat| {
            let slot = cat.slot_of(4).unwrap();
            cat.untagged.contains(slot)
                && !cat.by_suggested_tag.contains_key(&saved[0].tag_id)
                && !cat.tag_names.iter().any(|(id, _)| *id == saved[0].tag_id)
        })
        .unwrap()
    );
    assert!(s.tag_id_by_name("river").is_none());
    assert!(s.tag_id_by_name("silver").is_none());
    assert_eq!(lib.bootstrap().unwrap().tag_catalog[&existing].name, "SKY");
    assert!(s.redo_last_edit());
    assert_eq!(s.tag_id_by_name("river"), Some(added.tag_id));
    assert_eq!(tags(&s, 4), saved);
    assert_eq!(tags(&s, 3)[1], *added);
    drop((s, lib));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn undo_protects_preexisting_assignments_and_later_confirmations() {
    let (mut s, dir) = library("review-clash");
    let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
        &mut s,
        &[crate::prompt_tags::PLUGIN_ID],
    );
    seed_ready(&mut s, ItemId(3), "lily");
    let review = s.tag_review.as_mut().unwrap();
    review.suggested = true;
    review.rows[0]
        .tags
        .push(Choice::new("lantern".into(), Some(9100)));
    review.rows[0]
        .tags
        .push(Choice::new("garden".into(), Some(8200)));
    let lib = s.live_library.clone().unwrap();
    let old = lib.batch_add_tag(&[ItemId(3)], "lily", 1000).unwrap();
    s.save_reviewed_tags();
    settle(&mut s);
    assert_eq!(tags(&s, 3).len(), 3);
    assert_eq!(tags(&s, 3)[0].tag_id, old);
    assert_eq!(tags(&s, 3)[1].provenance.confidence_bps, Some(9100));
    let accepted = lib.add_tag(ItemId(3), "lantern", 1234).unwrap();
    assert!(s.undo_last_edit());
    let after = tags(&s, 3);
    assert_eq!(after.len(), 2);
    assert!(after.iter().any(|a| a.tag_id == accepted && !a.suggested));
    assert!(
        after
            .iter()
            .any(|a| a.tag_id == old && a.provenance.updated_at_ms == 1000)
    );
    assert!(s.redo_last_edit());
    assert_eq!(tags(&s, 3).len(), 3);
    assert!(
        tags(&s, 3)
            .iter()
            .any(|a| a.tag_id == accepted && !a.suggested)
    );
    drop((s, lib));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn approval_needs_an_active_library_unlocked_state_and_enabled_plugin() {
    let (mut s, dir) = library("review-refusal");
    let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
        &mut s,
        &[crate::prompt_tags::PLUGIN_ID],
    );
    seed_ready(&mut s, ItemId(4), "orange");
    s.prefs.read_only_mode = true;
    s.save_reviewed_tags();
    assert!(!s.saving_review());
    s.prefs.read_only_mode = false;
    crate::plugins::set_plugin_enabled(&mut s, crate::prompt_tags::PLUGIN_ID, false);
    s.save_reviewed_tags();
    assert!(!s.saving_review());
    assert!(s.drain_auto_tag());
    assert!(s.tag_review.is_none() && s.dialog.is_none());
    crate::plugins::set_plugin_enabled(&mut s, crate::prompt_tags::PLUGIN_ID, true);
    seed_ready(&mut s, ItemId(4), "orange");
    s.actions.library_epoch += 1;
    s.save_reviewed_tags();
    assert!(!s.saving_review());
    assert!(s.drain_auto_tag());
    seed_ready(&mut s, ItemId(4), "orange");
    s.engage_lock_for_tests();
    s.save_reviewed_tags();
    s.drain_auto_tag();
    assert!(s.tag_review.is_none() && s.dialog.is_none());
    assert!(tags(&s, 4).is_empty());
    drop(s);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn large_reviews_keep_every_id_and_skip_one_page_without_writing_it() {
    let (mut s, dir) = library("review-paging");
    let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
        &mut s,
        &[crate::prompt_tags::PLUGIN_ID],
    );
    write_sample(&dir, 3, "red, orange");
    let mut ids: Vec<_> = (100..136).map(ItemId).collect();
    ids.push(ItemId(3));
    s.start_tag_review(&ids, Source::Prompt).unwrap();
    for index in 0..3 {
        settle(&mut s);
        let review = s.tag_review.as_ref().unwrap();
        assert_eq!(review.offset, index * PAGE);
        assert_eq!(review.rows.len(), PAGE);
        assert!(review.selected().next().is_none());
        s.next_tag_page();
    }
    settle(&mut s);
    let review = s.tag_review.as_ref().unwrap();
    assert_eq!(review.rows.len(), 1);
    assert_eq!(review.rows[0].id, ItemId(3));
    assert_eq!(review.selected().count(), 2);
    s.close_dialog();
    assert!(tags(&s, 3).is_empty());
    drop(s);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn old_preferences_never_enable_scans_on_import() {
    let prefs: crate::state::DesktopPreferences = serde_json::from_str(
        r#"{"auto_tag_on_import":true,"auto_tag_extract_comfy_prompts":true}"#,
    )
    .unwrap();
    assert!(!prefs.wd3_review_on_import);
}

#[test]
fn review_buttons_keep_the_footer_visible_and_save_only_the_chosen_tags() {
    let (mut state, dir) = library("review-keys");
    let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
        &mut state,
        &[crate::prompt_tags::PLUGIN_ID],
    );
    write_sample(&dir, 3, "pond, reflection, trees");
    let ids = std::iter::once(ItemId(3))
        .chain((500..512).map(ItemId))
        .collect::<Vec<_>>();
    state.start_tag_review(&ids, Source::Prompt).unwrap();
    settle(&mut state);
    let mut rt = rune::Runtime::new(
        state,
        crate::view,
        (1024.0, 640.0),
        rune::Env::new(true, 1.0),
    );
    rt.frame(0.0);
    rt.frame(0.5);
    let click = |rt: &mut rune::Runtime<DesktopState>, key: &str| {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} missing"));
        assert!(
            (0.0..1024.0).contains(&x) && (0.0..640.0).contains(&y),
            "{key} offscreen {x} {y}"
        );
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        rt.frame(0.5);
    };
    assert!(rt.presented("review-next").is_some());
    assert!(rt.presented("review-item-3").is_some());
    click(&mut rt, "review-toggle-all");
    assert!(rt.presented("review-save").is_none());
    click(&mut rt, "review-toggle-all");
    click(&mut rt, "review-tag-0-1");
    assert_eq!(rt.state.tag_review.as_ref().unwrap().selected().count(), 2);
    click(&mut rt, "review-suggested");
    assert!(!rt.state.tag_review.as_ref().unwrap().suggested);
    assert!(tags(&rt.state, 3).is_empty());
    click(&mut rt, "review-save");
    settle(&mut rt.state);
    rt.invalidate();
    rt.frame(0.0);
    rt.frame(0.5);
    assert_eq!(rt.state.tag_review.as_ref().unwrap().offset, PAGE);
    assert!(rt.presented("review-next").is_none());
    assert!(rt.presented("review-save").is_none());
    let added = tags(&rt.state, 3);
    assert_eq!(added.len(), 2);
    assert!(added.iter().all(|a| !a.suggested));
    assert!(rt.state.tag_id_by_name("reflection").is_none());
    click(&mut rt, "review-cancel");
    assert!(rt.state.dialog.is_none() && rt.state.tag_review.is_none());
    assert!(rt.state.undo_last_edit());
    assert!(tags(&rt.state, 3).is_empty());
    drop(rt);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn history_worker_keeps_reused_grouped_and_preexisting_vocabulary() {
    let (mut s, dir) = library("review-vocabulary");
    let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
        &mut s,
        &[crate::prompt_tags::PLUGIN_ID],
    );
    let lib = s.live_library.clone().unwrap();
    let old = lib.batch_add_tag(&[ItemId(5)], "EXISTING", 1).unwrap();
    lib.batch_remove_tag(&[ItemId(5)], old).unwrap();
    seed_ready(&mut s, ItemId(3), "existing");
    let review = s.tag_review.as_mut().unwrap();
    for name in ["shared", "grouped", "new"] {
        review.rows[0].tags.push(Choice::new(name.into(), None));
    }
    s.save_reviewed_tags();
    settle(&mut s);
    let shared = s.tag_id_by_name("shared").unwrap();
    let grouped = s.tag_id_by_name("grouped").unwrap();
    let created = s.tag_id_by_name("new").unwrap();
    assert_eq!(s.tag_id_by_name("existing"), Some(old));
    lib.batch_add_tag_id(&[ItemId(4)], shared, 2).unwrap();
    lib.set_tag_group(grouped, "Later edits", None).unwrap();
    s.waker = Some(Arc::new(|| {}));
    s.actions.sync_max_items = 1;
    let finish = |s: &mut DesktopState| {
        assert!(s.actions.worker_in_flight);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while s.actions.running {
            crate::actions::drain_action_results(s);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    assert!(s.undo_last_edit());
    finish(&mut s);
    assert!(tags(&s, 3).is_empty());
    assert_eq!(tags(&s, 4)[0].tag_id, shared);
    assert_eq!(s.tag_id_by_name("new"), None);
    let catalog = lib.bootstrap().unwrap().tag_catalog;
    assert!(catalog.contains_key(&old) && catalog.contains_key(&shared));
    assert_eq!(catalog[&grouped].group, "Later edits");
    assert!(!catalog.contains_key(&created));
    assert!(s.redo_last_edit());
    finish(&mut s);
    assert_eq!(s.tag_id_by_name("new"), Some(created));
    assert_eq!(tags(&s, 3).len(), 4);
    assert_eq!(tags(&s, 4)[0].tag_id, shared);
    assert!(s.undo_last_edit());
    finish(&mut s);
    assert!(s.tag_id_by_name("new").is_none());
    let reused = lib.batch_add_tag(&[ItemId(4)], "other", 3).unwrap();
    assert_eq!(reused, created);
    assert!(s.redo_last_edit());
    finish(&mut s);
    assert!(tags(&s, 3).iter().all(|t| t.tag_id != reused));
    assert_eq!(lib.bootstrap().unwrap().tag_catalog[&reused].name, "other");
    drop((s, lib));
    let _ = std::fs::remove_dir_all(dir);
}
