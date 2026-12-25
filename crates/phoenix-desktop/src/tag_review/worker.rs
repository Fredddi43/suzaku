//! An interactive review owns one worker and at most one page of results.
//! A disconnected review stops between files. Reuse the large model across
//! pages, then release it on the worker after a minute without a request.
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;

use phoenix_ai::tagger::LocalTagger;
use phoenix_core::ItemId;

use super::{Choice, ItemRow, Source};
use crate::library::{LiveLibrary, ReviewedTags};
use crate::wd3;

pub(super) enum Request {
    Scan(Vec<ItemId>),
    Save(ReviewedTags),
}

pub(super) enum Event {
    Progress(usize),
    Scanned(Vec<ItemRow>),
    CannotLoad(String),
    Saved(Result<ReviewedTags, String>),
    Stopped,
}

#[derive(Clone)]
pub(super) struct Worker {
    requests: mpsc::Sender<Request>,
    delivered: Arc<Mutex<Vec<Event>>>,
}

struct Sink {
    inbox: Weak<Mutex<Vec<Event>>>,
    waker: Option<rune::Waker>,
}

impl Sink {
    fn send(&self, event: Event) -> bool {
        let Some(inbox) = self.inbox.upgrade() else {
            return false;
        };
        inbox.lock().unwrap_or_else(|e| e.into_inner()).push(event);
        if let Some(wake) = &self.waker {
            wake();
        }
        true
    }
}

impl Worker {
    pub fn start(
        lib: Arc<LiveLibrary>,
        source: Source,
        model: Option<wd3::Install>,
        thresholds: (f32, f32),
        waker: Option<rune::Waker>,
    ) -> Result<Self, String> {
        let (requests, rx) = mpsc::channel();
        let delivered = Arc::default();
        let sink = Sink {
            inbox: Arc::downgrade(&delivered),
            waker,
        };
        std::thread::Builder::new()
            .name("tag-review".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run(&lib, source, model, thresholds, &sink, rx);
                }));
                if result.is_err() {
                    sink.send(Event::Stopped);
                }
            })
            .map_err(|e| format!("Could not start tag review. {e}"))?;
        Ok(Self {
            requests,
            delivered,
        })
    }

    pub fn send(&self, request: Request) -> bool {
        self.requests.send(request).is_ok()
    }

    pub fn drain(&self) -> Vec<Event> {
        std::mem::take(&mut *self.delivered.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn run(
    lib: &LiveLibrary,
    source: Source,
    install: Option<wd3::Install>,
    thresholds: (f32, f32),
    sink: &Sink,
    rx: mpsc::Receiver<Request>,
) {
    let mut model: Option<Box<dyn LocalTagger>> = None;
    loop {
        let request = if model.is_some() {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(r) => r,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    model = None;
                    continue;
                }
            }
        } else if let Ok(r) = rx.recv() {
            r
        } else {
            break;
        };
        match request {
            Request::Save(batch) => {
                let saved = lib
                    .apply_reviewed_tags(&batch, true)
                    .map_err(|e| e.to_string());
                if !sink.send(Event::Saved(saved)) {
                    return;
                }
            }
            Request::Scan(ids) => {
                let mut rows = Vec::with_capacity(ids.len());
                for (index, id) in ids.into_iter().enumerate() {
                    if !sink.send(Event::Progress(index)) {
                        return;
                    }
                    let (name, existing) = match lib.review_target(id) {
                        Ok(Some(info)) => info,
                        Ok(None) => {
                            rows.push(ItemRow::missing(id, "Item was removed or moved to Trash"));
                            continue;
                        }
                        Err(e) => {
                            rows.push(ItemRow::missing(id, &e.to_string()));
                            continue;
                        }
                    };
                    let mut row = ItemRow {
                        id,
                        name,
                        thumb: None,
                        tags: vec![],
                        note: None,
                    };
                    let Some(path) = lib.original_asset(id) else {
                        row.note = Some("Original file is unavailable".into());
                        rows.push(row);
                        continue;
                    };
                    let ext = path
                        .extension()
                        .and_then(|v| v.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let supported = match source {
                        Source::Prompt => matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp"),
                        Source::Image => matches!(
                            ext.as_str(),
                            "png"
                                | "jpg"
                                | "jpeg"
                                | "webp"
                                | "gif"
                                | "bmp"
                                | "tif"
                                | "tiff"
                                | "ico"
                        ),
                    };
                    if !supported {
                        row.note = Some("Unsupported file type".into());
                        rows.push(row);
                        continue;
                    }
                    row.thumb = lib
                        .resolve_thumb_for_item(id)
                        .or_else(|| Some(path.clone()));
                    let proposals = match source {
                        Source::Prompt => crate::prompt_tags::extract(&path).map(|names| {
                            names
                                .into_iter()
                                .map(|name| Choice::new(name, None))
                                .collect::<Vec<_>>()
                        }),
                        Source::Image => {
                            if model.is_none() {
                                let Some(install) = install.as_ref() else {
                                    sink.send(Event::CannotLoad("Set up WD3 first".into()));
                                    return;
                                };
                                match install.open(thresholds.0, thresholds.1) {
                                    Ok(tagger) => model = Some(Box::new(tagger)),
                                    Err(e) => {
                                        sink.send(Event::CannotLoad(e));
                                        return;
                                    }
                                }
                            }
                            if sink.inbox.strong_count() == 0 {
                                return;
                            }
                            model
                                .as_ref()
                                .expect("model loaded")
                                .tag_image(&path)
                                .map(|out| {
                                    out.tags
                                        .into_iter()
                                        .map(|t| {
                                            Choice::new(
                                                t.name,
                                                Some((t.confidence * 10_000.0).round() as u16),
                                            )
                                        })
                                        .collect()
                                })
                                .map_err(|e| e.to_string())
                        }
                    };
                    match proposals {
                        Ok(names) if names.is_empty() => {
                            row.note = Some(
                                match source {
                                    Source::Image => "No tags met your confidence thresholds",
                                    Source::Prompt => "No supported positive prompt tags found",
                                }
                                .into(),
                            );
                        }
                        Ok(names) => {
                            let mut seen = existing;
                            row.tags = names
                                .into_iter()
                                .filter(|t| seen.insert(t.name.to_ascii_lowercase()))
                                .collect();
                            if row.tags.is_empty() {
                                row.note = Some("These tags are already on the item".into());
                            }
                        }
                        Err(e) => row.note = Some(e),
                    }
                    rows.push(row);
                }
                if !sink.send(Event::Scanned(rows)) {
                    return;
                }
            }
        }
    }
}
