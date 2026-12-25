//! Image prediction and positive prompt extraction are separate actions.
//! Both yield an explicit, cancellable review. Only its save button can write.

#[cfg(test)]
pub(crate) mod tests;
mod ui;
mod worker;

use std::path::PathBuf;
use std::sync::Arc;

use phoenix_core::ItemId;

use crate::dialogs::Dialog;
use crate::library::{Assignment, ReviewedTags};
use crate::state::{DesktopState, SettingsTab, TagDisplayInfo};
use crate::undo::Edit;
use worker::{Event, Request, Worker};

pub(crate) use ui::dialog;

const PAGE: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Image,
    Prompt,
}

impl Source {
    fn plugin(self) -> &'static str {
        match self {
            Self::Image => crate::autotagger::PLUGIN_ID,
            Self::Prompt => crate::prompt_tags::PLUGIN_ID,
        }
    }

    fn provenance(self) -> &'static str {
        match self {
            Self::Image => "ai:wd-eva02-large-tagger-v3",
            Self::Prompt => "metadata:positive-prompt",
        }
    }
}

#[derive(Clone)]
struct Choice {
    name: String,
    confidence_bps: Option<u16>,
    checked: bool,
}

impl Choice {
    fn new(name: String, confidence_bps: Option<u16>) -> Self {
        Self {
            name,
            confidence_bps,
            checked: true,
        }
    }
}

#[derive(Clone)]
struct ItemRow {
    id: ItemId,
    name: String,
    thumb: Option<PathBuf>,
    tags: Vec<Choice>,
    note: Option<String>,
}

impl ItemRow {
    fn missing(id: ItemId, reason: &str) -> Self {
        Self {
            id,
            name: format!("Item {}", id.0),
            thumb: None,
            tags: Vec::new(),
            note: Some(reason.into()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Scanning(usize),
    Ready,
    Saving,
    Failed,
}

#[derive(Clone)]
pub(crate) struct Review {
    source: Source,
    epoch: u64,
    ids: Arc<[ItemId]>,
    offset: usize,
    rows: Vec<ItemRow>,
    phase: Phase,
    suggested: bool,
    error: Option<String>,
    worker: Worker,
}

impl Review {
    fn end(&self) -> usize {
        (self.offset + PAGE).min(self.ids.len())
    }

    fn scan_page(&mut self) {
        self.rows.clear();
        self.error = None;
        self.phase = Phase::Scanning(0);
        if !self
            .worker
            .send(Request::Scan(self.ids[self.offset..self.end()].to_vec()))
        {
            self.failed("The scan stopped. Close and try again.".into());
        }
    }

    fn failed(&mut self, reason: String) {
        self.error = Some(reason);
        self.phase = Phase::Failed;
    }

    fn selected(&self) -> impl Iterator<Item = Assignment> + '_ {
        self.rows.iter().flat_map(|row| {
            row.tags.iter().filter(|c| c.checked).map(|c| Assignment {
                item: row.id,
                name: c.name.clone(),
                confidence_bps: c.confidence_bps,
                tag: None,
            })
        })
    }
}

impl DesktopState {
    pub fn trigger_auto_tag(&mut self, ids: &[ItemId]) {
        if let Err(msg) = self.start_tag_review(ids, Source::Image) {
            self.quick_toast(msg);
        }
    }

    pub(crate) fn start_tag_review(
        &mut self,
        ids: &[ItemId],
        source: Source,
    ) -> Result<(), String> {
        if self.is_read_only() {
            return Err("Read-only mode is on — cannot add tags".into());
        }
        if ids.is_empty() {
            return Err("Select images to review first".into());
        }
        if self.lock.locked
            || self.library_is_opening()
            || self.dialog.is_some()
            || self.tag_review.is_some()
        {
            return Err("Finish the current dialog before starting a tag review".into());
        }
        if !crate::plugins::is_plugin_enabled(self, source.plugin()) {
            return Err("Enable the tagging plugin in Settings → Plugins first".into());
        }
        if source == Source::Image && !self.wd3_ready() {
            self.open_settings(SettingsTab::AutoTagging);
            return Err("Set up WD3 before tagging images".into());
        }
        let lib = self
            .live_library
            .clone()
            .ok_or("Open a library to review tags")?;
        let worker = Worker::start(
            lib,
            source,
            self.wd3_install(),
            (
                self.prefs.auto_tag_general_threshold,
                self.prefs.auto_tag_character_threshold,
            ),
            self.waker.clone(),
        )?;
        let mut review = Review {
            source,
            epoch: self.actions.library_epoch,
            ids: ids.into(),
            offset: 0,
            rows: Vec::new(),
            phase: Phase::Scanning(0),
            suggested: self.prefs.auto_tag_stage_as_suggestions,
            error: None,
            worker,
        };
        self.open_dialog(Dialog::ReviewTags);
        review.scan_page();
        self.tag_review = Some(review);
        Ok(())
    }

    pub fn saving_review(&self) -> bool {
        self.tag_review
            .as_ref()
            .is_some_and(|r| r.phase == Phase::Saving)
    }

    fn next_tag_page(&mut self) {
        let Some(review) = self.tag_review.as_mut() else {
            return;
        };
        review.offset = review.end();
        if review.offset < review.ids.len() && self.dialog == Some(Dialog::ReviewTags) {
            review.scan_page();
        } else {
            self.tag_review = None;
            if self.dialog == Some(Dialog::ReviewTags) {
                self.dialog = None;
            }
        }
    }

    pub(crate) fn save_reviewed_tags(&mut self) {
        let Some(review) = self.tag_review.as_ref() else {
            return;
        };
        if self.dialog != Some(Dialog::ReviewTags)
            || self.lock.locked
            || review.epoch != self.actions.library_epoch
            || review.phase != Phase::Ready
            || !crate::plugins::is_plugin_enabled(self, review.source.plugin())
        {
            return;
        }
        if self.actions.running || self.actions.worker_in_flight || self.is_read_only() {
            return;
        }
        let batch = ReviewedTags {
            source: review.source.provenance().into(),
            suggested: review.suggested,
            stamp: crate::filters::now_ms(),
            entries: review.selected().collect(),
            vocabulary: Default::default(),
        };
        if batch.entries.is_empty() {
            return;
        }
        let review = self.tag_review.as_mut().unwrap();
        if !review.worker.send(Request::Save(batch)) {
            review.failed("Could not start saving. Close and try again.".into());
            return;
        }
        // Reserve the same write guard as a large Action, including Undo/Redo.
        // The guard lasts for this one SQLite transaction, never for inference.
        self.actions.running = true;
        self.actions.worker_in_flight = true;
        self.actions.run_label = "Saving tags".into();
        review.phase = Phase::Saving;
        review.error = None;
    }

    pub(crate) fn refresh_reviewed_tags(&mut self) {
        self.invalidate_tags_browser();
        crate::inspector::invalidate_multi_tags();
        self.sync_selected_detail();
        self.refresh_counts();
        self.refresh_live_query();
    }

    fn finish_review_save(&mut self, batch: ReviewedTags) {
        let count = batch.entries.len();
        if count != 0 {
            for entry in &batch.entries {
                if let Some(tag) = entry.tag {
                    self.tag_catalog
                        .entry(tag)
                        .or_insert_with(|| TagDisplayInfo {
                            name: entry.name.clone(),
                            group: "General".into(),
                        });
                }
            }
            let batch = Arc::new(batch);
            let what = if batch.suggested {
                "suggestions"
            } else {
                "tags"
            };
            self.record_undo(
                format!("Add reviewed {what}"),
                Edit::ReviewedTags {
                    batch: batch.clone(),
                    add: false,
                },
                Edit::ReviewedTags { batch, add: true },
            );
            self.refresh_reviewed_tags();
            if !self.lock.locked {
                self.notify(
                    crate::prefs_ext::NotifyKind::AutoTag,
                    format!("Saved {count} {what}"),
                );
            }
        } else if !self.lock.locked {
            self.quick_toast("No new tags to save");
        }
        self.next_tag_page();
    }

    pub fn drain_auto_tag(&mut self) -> bool {
        if !self.pending_tag_review.is_empty()
            && self.tag_review.is_none()
            && !self.lock.locked
            && !self.viewer_open
            && self.dialog.is_none()
            && !self.modal_overlay_open()
            && !self.actions.running
            && !self.library_is_opening()
        {
            let ids = std::mem::take(&mut self.pending_tag_review);
            if self.prefs.wd3_review_on_import
                && !self.is_read_only()
                && self.wd3_ready()
                && crate::plugins::is_plugin_enabled(self, crate::autotagger::PLUGIN_ID)
            {
                self.trigger_auto_tag(&ids);
                return true;
            }
        }
        let Some(review) = &self.tag_review else {
            return false;
        };
        if review.phase != Phase::Saving
            && (review.epoch != self.actions.library_epoch
                || self.dialog != Some(Dialog::ReviewTags)
                || self.lock.locked
                || !crate::plugins::is_plugin_enabled(self, review.source.plugin()))
        {
            self.tag_review = None;
            if self.dialog == Some(Dialog::ReviewTags) {
                self.dialog = None;
            }
            return true;
        }
        let events = review.worker.drain();
        if events.is_empty() {
            return false;
        }
        for event in events {
            let Some(review) = self.tag_review.as_mut() else {
                break;
            };
            match event {
                Event::Progress(i) => review.phase = Phase::Scanning(i),
                Event::Scanned(rows) => {
                    review.rows = rows;
                    review.phase = Phase::Ready;
                }
                Event::CannotLoad(reason) => {
                    review.failed(reason.clone());
                    self.wd3_failed(reason);
                }
                Event::Stopped => {
                    if review.phase == Phase::Saving {
                        self.clear_running();
                    }
                    if let Some(r) = &mut self.tag_review {
                        r.failed("The local tagger stopped. Close and try again.".into());
                    }
                }
                Event::Saved(result) => {
                    self.clear_running();
                    match result {
                        Ok(batch) => self.finish_review_save(batch),
                        Err(e) => {
                            if let Some(r) = &mut self.tag_review {
                                r.error = Some(format!("Could not save tags. {e}"));
                                r.phase = Phase::Ready;
                            }
                        }
                    }
                }
            }
        }
        true
    }
}
