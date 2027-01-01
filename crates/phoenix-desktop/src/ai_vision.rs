//! "Describe image": the one place library media goes to a model, and only the **vision** task's
//! model. The inspector shows a Describe action on image items; the assistant can ask for the same
//! thing with its `describe_image` tool.
//!
//! * The model comes from Settings → AI Models → Task models → Vision: a llama-server on this
//!   computer (with its mmproj), or a remote vision model. Nothing is described until one is picked.
//! * **A remote account is asked first.** The pick's host is decided from its real base URL; when
//!   it is not this computer the inspector (or the assistant) says "this sends the image to <host>"
//!   and sends nothing until the user confirms, every time.
//! * Only a downscaled JPEG copy (longest side 1280 px) is sent, built from the original file in
//!   memory. No file is written, and nothing is ever written to an Eagle library folder.
//! * The result (a caption and a few suggested tags) is shown in the inspector. It changes nothing
//!   by itself: **Save as note** writes the annotation (a normal, undoable edit in Suzaku's own
//!   database) and tag chips add a tag when clicked. There is no stored suggestion: dismissing it
//!   discards it.

use std::io::Cursor;
use std::path::Path;

use base64::Engine as _;
use image::ImageReader;
use phoenix_ai::client::ProviderClient;
use phoenix_ai::llm::{ChatMessage, ImageContent};
use phoenix_ai::tools_fallback::extract_json_object;
use phoenix_ai::wire::ChatOptions;
use phoenix_core::ItemId;
use rune::{El, col, row, text};

use crate::ai_keys::resolve_key;
use crate::ai_settings::{AiTask, provider_host, provider_is_remote};
use crate::assets;
use crate::state::{AssistantMessage, DesktopState};
use crate::theme as ui;
use crate::theme::{PhoenixTheme, TYPE_META, TYPE_MICRO, TYPE_MICRO_SEMIBOLD};

/// Longest side of the copy sent to a model.
const MAX_EDGE: u32 = 1280;
/// Largest source image decoded (pixels on a side) and file read.
const MAX_SOURCE_EDGE: u32 = 20_000;
const MAX_SOURCE_BYTES: u64 = 256 * 1024 * 1024;
/// Most suggested tags kept.
const MAX_TAGS: usize = 8;

const PROMPT: &str = "Describe this image for a media library. Reply with one JSON object and nothing else: \
{\"caption\": \"one or two plain sentences saying what the image shows\", \"tags\": [\"up to eight short lowercase tags\"]}. \
Describe only what is visible; do not guess names of real people.";

/// Where a describe request came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionSource {
    Inspector,
    Assistant,
}

/// A finished description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptionEntry {
    pub caption: String,
    pub tags: Vec<String>,
    /// `provider · model` that wrote it.
    pub by: String,
}

/// A request waiting for the user to confirm sending the image to a remote host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptionConfirm {
    pub item: ItemId,
    pub source: CaptionSource,
    pub host: String,
    pub provider: crate::prefs_ext::AiProvider,
    pub model: String,
}

/// Extensions of the images the app can decode and describe.
pub fn is_describable_ext(ext: &str) -> bool {
    matches!(
        ext.trim_start_matches('.').to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "tif" | "tiff"
    )
}

/// Reads `path`, downscales it so its longest side is at most [`MAX_EDGE`] and returns a JPEG.
pub fn prepare_image(path: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read the image: {e}"))?;
    if !meta.is_file() || meta.len() > MAX_SOURCE_BYTES {
        return Err("that file is too large to describe".to_string());
    }
    let mut reader = ImageReader::open(path)
        .map_err(|e| format!("cannot open the image: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("cannot read the image: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_EDGE);
    limits.max_image_height = Some(MAX_SOURCE_EDGE);
    limits.max_alloc = Some(1 << 30);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| format!("Suzaku cannot read this image format for AI description ({e})"))?;
    let scaled = if decoded.width().max(decoded.height()) > MAX_EDGE {
        decoded.resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let rgb = scaled.to_rgb8();
    let mut out = Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
        .encode_image(&rgb)
        .map_err(|e| format!("cannot prepare the image: {e}"))?;
    Ok(out.into_inner())
}

/// A caption and tags from a model's reply: the JSON object asked for, or, when the model just
/// wrote prose, that prose as the caption.
pub fn parse_caption(reply: &str) -> (String, Vec<String>) {
    let (caption, raw_tags) = match extract_json_object(reply) {
        Some(v) if v["caption"].is_string() || v["tags"].is_array() => (
            v["caption"].as_str().unwrap_or_default().trim().to_string(),
            v["tags"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|t| t.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
        ),
        _ => (reply.trim().to_string(), Vec::new()),
    };
    let mut tags: Vec<String> = Vec::new();
    for t in raw_tags {
        let t = t.trim().trim_start_matches('#').to_lowercase();
        if t.is_empty() || t.chars().count() > 40 || t.contains(',') || tags.contains(&t) {
            continue;
        }
        tags.push(t);
        if tags.len() == MAX_TAGS {
            break;
        }
    }
    (caption.chars().take(600).collect(), tags)
}

impl DesktopState {
    /// The description result for `id`, if any: `Ok` entry or an error line.
    pub fn caption_result(&self, id: ItemId) -> Option<Result<CaptionEntry, String>> {
        self.ai_rt.lock().captions.get(&id.0).cloned()
    }

    pub fn caption_busy(&self, id: ItemId) -> bool {
        self.ai_rt.lock().caption_busy.contains(&id.0)
    }

    pub fn dismiss_caption(&mut self, id: ItemId) {
        self.ai_rt.lock().captions.remove(&id.0);
    }

    /// The pending "send this image to <host>?" question, if any.
    pub fn caption_confirm(&self) -> Option<&CaptionConfirm> {
        self.ai_ui.caption_confirm.as_ref()
    }

    pub fn cancel_caption_confirm(&mut self) {
        self.ai_ui.caption_confirm = None;
    }

    /// The user said yes: send the image.
    pub fn confirm_caption(&mut self) {
        if let Some(c) = self.ai_ui.caption_confirm.take() {
            let same_pick = self
                .prefs
                .ai_models
                .default_vision
                .as_ref()
                .is_some_and(|p| p.provider == c.provider.id && p.model == c.model);
            if !same_pick || self.ai_provider(&c.provider.id) != Some(&c.provider) {
                self.status_toast =
                    Some("Vision settings changed. Request the description again.".into());
                return;
            }
            self.start_caption_job(c.item);
        }
    }

    fn start_caption_job(&mut self, id: ItemId) {
        let Some(pick) = self.prefs.ai_models.default_vision.clone() else {
            return;
        };
        let Some(provider) = self.ai_provider(&pick.provider).cloned() else {
            return;
        };
        let Some(path) = self.item_original_path(id) else {
            self.status_toast =
                Some("That image has no file on this computer to describe".to_string());
            return;
        };
        {
            let mut shared = self.ai_rt.lock();
            if !shared.caption_busy.insert(id.0) {
                return;
            }
            shared.captions.remove(&id.0);
        }
        let (rt, waker, store) = (
            self.ai_rt.clone(),
            self.waker.clone(),
            self.ai_ui.key_store.clone(),
        );
        let by = format!("{} · {}", provider.name, pick.model);
        let job = move || {
            let result = (|| -> Result<CaptionEntry, String> {
                let jpeg = prepare_image(&path)?;
                let key = resolve_key(
                    store.as_ref(),
                    &provider.id,
                    &provider.base_url,
                    &provider.api_key_env,
                )?;
                // Images are allowed here and only here: the user chose this account for vision
                // (and confirmed, when it is remote).
                let client = ProviderClient::new(provider.spec(), &provider.base_url, key)
                    .with_images_allowed(true);
                let mut msg = ChatMessage::new("user", PROMPT);
                msg.images.push(ImageContent {
                    media_type: "image/jpeg".to_string(),
                    base64: base64::engine::general_purpose::STANDARD.encode(&jpeg),
                });
                let reply = client
                    .complete_with_tools(
                        &pick.model,
                        &[msg],
                        &[],
                        ChatOptions {
                            max_tokens: Some(500),
                            temperature: Some(0.2),
                            ..Default::default()
                        },
                    )
                    .map_err(|e| {
                        crate::ai_vision::explain(&e.to_string(), &provider.name, &pick.model)
                    })?;
                let (caption, tags) = parse_caption(&reply.content);
                if caption.is_empty() && tags.is_empty() {
                    return Err(format!(
                        "{} sent no description. Try another vision model.",
                        provider.name
                    ));
                }
                Ok(CaptionEntry { caption, tags, by })
            })();
            let mut shared = rt.lock();
            shared.caption_busy.remove(&id.0);
            shared.captions.insert(id.0, result);
            drop(shared);
            if let Some(w) = &waker {
                w();
            }
        };
        if self.waker.is_some() {
            if std::thread::Builder::new()
                .name("suzaku-caption".into())
                .spawn(job)
                .is_err()
            {
                self.ai_rt.lock().caption_busy.remove(&id.0);
                self.status_toast = Some("Could not start the description".to_string());
            }
        } else {
            job();
        }
    }

    /// Writes the caption as the item's note (replacing a note that is there).
    pub fn save_caption_as_note(&mut self, id: ItemId) {
        let Some(Ok(entry)) = self.caption_result(id) else {
            return;
        };
        if self.reject_if_item_edit_blocked("save the description as a note") {
            return;
        }
        self.apply_item_annotation(id, entry.caption.chars().take(600).collect());
    }

    /// Adds one suggested tag to the item (the same edit as typing it in the inspector).
    pub fn add_caption_tag(&mut self, id: ItemId, tag: &str) {
        if self.reject_if_item_edit_blocked("add a tag") {
            return;
        }
        self.apply_items_add_tag(&[id], tag);
    }
}

/// A provider error in the words the inspector shows.
pub(crate) fn explain(raw: &str, provider: &str, model: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("send_images_allowed") {
        return "Images are not allowed to this account.".to_string();
    }
    if lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("api key")
    {
        return format!("{provider} did not accept the API key. Check it in Settings → AI Models.");
    }
    if lower.contains("429") {
        return format!(
            "{provider} says you are sending too many requests or are out of quota. Try again shortly."
        );
    }
    if lower.contains("404")
        || (lower.contains("model")
            && (lower.contains("not found") || lower.contains("does not exist")))
    {
        return format!(
            "{provider} does not have a model called “{model}”, or it cannot read images. Pick another vision model."
        );
    }
    if lower.contains("could not connect") || lower.contains("timed out") {
        return format!("Could not reach {provider}: {raw}");
    }
    format!("{provider} could not describe the image: {raw}")
}

/// Asks for a description of `id`. Returns the sentence the assistant's tool reports back.
///
/// With no vision model picked, or a remote one the user has not confirmed, nothing is sent.
pub fn request_caption(s: &mut DesktopState, id: ItemId, source: CaptionSource) -> String {
    let Some(pick) = s.prefs.ai_models.default_vision.clone() else {
        s.status_toast_filter = None;
        s.status_toast =
            Some("Pick a vision model in Settings → AI Models → Task models first".to_string());
        return "No vision model is chosen, so nothing was sent. Tell the user to pick one in Settings → AI Models → Task models.".to_string();
    };
    let Some(provider) = s.ai_provider(&pick.provider).cloned() else {
        return "The chosen vision model's account no longer exists.".to_string();
    };
    let ext = s
        .store
        .get_by_id(id)
        .map(|it| it.ext.clone())
        .or_else(|| {
            s.selected_item_detail
                .as_ref()
                .filter(|d| d.id == id)
                .map(|d| d.ext.clone())
        })
        .unwrap_or_default();
    if !is_describable_ext(&ext) {
        return format!(
            "This item ({}) is not an image Suzaku can describe.",
            if ext.is_empty() {
                "no extension".to_string()
            } else {
                ext
            }
        );
    }
    if provider_is_remote(&provider) {
        let host = provider_host(&provider);
        s.ai_ui.caption_confirm = Some(CaptionConfirm {
            item: id,
            source,
            host: host.clone(),
            provider: provider.clone(),
            model: pick.model,
        });
        if source == CaptionSource::Assistant {
            s.assistant_messages.push(AssistantMessage {
                role: "assistant".to_string(),
                content: format!(
                    "To describe this image I would send a copy of it to {host} ({}). Nothing has been sent. Confirm below to send it.",
                    provider.name
                ),
                proposal: None,
            });
            crate::assistant::sync_active_thread(s);
        }
        return format!(
            "Waiting for the user to confirm sending the image to {host}. Nothing has been sent."
        );
    }
    s.start_caption_job(id);
    "Describing the image with the vision model on this computer. The result appears in the inspector.".to_string()
}

// ── Inspector ────────────────────────────────────────────────────────────────────────────

/// The "AI description" block of the inspector, for describable images only.
pub fn inspector_section(
    item: &phoenix_core::Item,
    state: &DesktopState,
    theme: &PhoenixTheme,
) -> Option<El> {
    if !is_describable_ext(&item.ext) {
        return None;
    }
    let id = item.id;
    let pick = state.ai_task_pick(AiTask::Vision);
    let provider = pick.and_then(|p| state.ai_provider(&p.provider));
    let mut block = col().key("ai-describe").w_full().gap(4.0).child(
        text("AI DESCRIPTION")
            .font(TYPE_MICRO_SEMIBOLD)
            .color(theme.text_tertiary),
    );
    let confirm = state.caption_confirm().filter(|c| c.item == id).cloned();
    let busy = state.caption_busy(id);
    let result = state.caption_result(id);
    match (&provider, &confirm, busy, &result) {
        (_, Some(c), _, _) => {
            block = block
                .child(
                    text(format!(
                        "This sends a copy of the image (scaled down) to {}. Send it?",
                        c.host
                    ))
                    .key("ai-describe-confirm-text")
                    .font(TYPE_META)
                    .color(theme.text_secondary)
                    .w_full()
                    .wrap(),
                )
                .child(
                    row()
                        .gap(ui::GAP_INLINE)
                        .child(
                            crate::settings::small_button(
                                "ai-describe-send",
                                "Send image",
                                &assets::CHECK,
                                theme,
                            )
                            .on_press(|s: &mut DesktopState| s.confirm_caption()),
                        )
                        .child(
                            crate::settings::small_button(
                                "ai-describe-cancel",
                                "Don't send",
                                &assets::X_MARK,
                                theme,
                            )
                            .on_press(|s: &mut DesktopState| s.cancel_caption_confirm()),
                        ),
                );
        }
        (_, None, true, _) => {
            block = block.child(
                text("Describing…")
                    .key("ai-describe-busy")
                    .font(TYPE_META)
                    .color(theme.text_secondary),
            );
        }
        (_, None, false, Some(Ok(entry))) => {
            block = block
                .child(
                    text(entry.caption.clone())
                        .key("ai-describe-caption")
                        .font(TYPE_META)
                        .color(theme.text_primary)
                        .w_full()
                        .wrap(),
                )
                .child(
                    text(format!("by {}", entry.by))
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary),
                );
            if !entry.tags.is_empty() {
                let mut chips = row().w_full().flex_wrap().gap(4.0);
                for (i, tag) in entry.tags.iter().enumerate() {
                    let t = tag.clone();
                    chips = chips.child(
                        crate::settings::small_button(
                            format!("ai-describe-tag-{i}"),
                            format!("+ {tag}"),
                            &assets::TAG_ICON,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| s.add_caption_tag(id, &t)),
                    );
                }
                block = block.child(chips);
            }
            block = block.child(
                row()
                    .gap(ui::GAP_INLINE)
                    .child(
                        crate::settings::small_button(
                            "ai-describe-save",
                            "Save as note",
                            &assets::CHECK,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| s.save_caption_as_note(id)),
                    )
                    .child(
                        crate::settings::small_button(
                            "ai-describe-dismiss",
                            "Dismiss",
                            &assets::X_MARK,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| s.dismiss_caption(id)),
                    ),
            );
        }
        (_, None, false, Some(Err(e))) => {
            block = block
                .child(
                    text(e.clone())
                        .key("ai-describe-error")
                        .font(TYPE_META)
                        .color(rgba_bad(theme))
                        .w_full()
                        .wrap(),
                )
                .child(
                    crate::settings::small_button(
                        "ai-describe-dismiss",
                        "Dismiss",
                        &assets::X_MARK,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| s.dismiss_caption(id)),
                );
        }
        (Some(p), None, false, None) => {
            let where_to = if provider_is_remote(p) {
                format!("sends it to {} after you confirm", provider_host(p))
            } else {
                "runs on this computer".to_string()
            };
            block = block
                .child(
                    text(format!(
                        "{} · {where_to}",
                        pick.map_or("", |m| m.model.as_str())
                    ))
                    .font(TYPE_MICRO)
                    .color(theme.text_tertiary)
                    .w_full()
                    .wrap(),
                )
                .child(
                    crate::settings::small_button(
                        "ai-describe-run",
                        "Describe image",
                        &assets::SPARKLE,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| {
                        request_caption(s, id, CaptionSource::Inspector);
                    }),
                );
        }
        (None, None, false, None) => {
            block = block
                .child(text("Pick a vision model to describe images with. Nothing is sent until you do.").font(TYPE_META).color(theme.text_tertiary).w_full().wrap())
                .child(
                    crate::settings::small_button("ai-describe-setup", "Choose a vision model…", &assets::SETTINGS_GEAR, theme).on_press(
                        |s: &mut DesktopState, tx: &mut rune::Tx| {
                            crate::viewer::leave_for_panel(s, tx);
                            s.set_ai_section(crate::ai_settings::AiSection::Tasks);
                            s.ai_ui.task_open = None;
                            s.toggle_ai_task_picker(crate::ai_settings::AiTask::Vision);
                            s.open_settings(crate::state::SettingsTab::AiModels);
                            tx.focus_when_shown("set-ai-task-vision", false);
                        },
                    ),
                );
        }
    }
    Some(block)
}

fn rgba_bad(theme: &PhoenixTheme) -> rune::Color {
    if theme.dark {
        ui::rgba(248, 113, 113, 1.0)
    } else {
        ui::rgba(185, 28, 28, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs_ext::{AiProvider, ModelRef};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    const KEY: &str = "sk-test-NOT-A-REAL-KEY";

    fn png(dir: &Path, name: &str, w: u32, h: u32) -> std::path::PathBuf {
        let p = dir.join(name);
        image::RgbaImage::from_pixel(w, h, image::Rgba([200, 30, 30, 255]))
            .save(&p)
            .unwrap();
        p
    }

    fn serve_once(body: &str) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = body.to_string();
        let join = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut buf = vec![0u8; 1 << 20];
            let mut n = 0;
            loop {
                let k = stream.read(&mut buf[n..]).unwrap_or(0);
                n += k;
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let len = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if n >= split + 4 + len {
                        break;
                    }
                }
                if k == 0 {
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        (format!("http://{addr}/v1"), join)
    }

    fn reply(content: &str) -> String {
        serde_json::json!({"choices":[{"message":{"role":"assistant","content":content}}]})
            .to_string()
    }

    fn state_with_vision(base: &str, kind: &str) -> DesktopState {
        let mut s = DesktopState::default();
        s.prefs.ai_models.providers.push(AiProvider {
            id: "v".into(),
            name: "Vision Co".into(),
            base_url: base.into(),
            models: vec!["vl".into()],
            kind: kind.into(),
            ..Default::default()
        });
        s.prefs.ai_models.default_vision = Some(ModelRef {
            provider: "v".into(),
            model: "vl".into(),
        });
        s.ai_ui
            .key_store
            .set(&crate::ai_keys::key_account("v", base), KEY)
            .unwrap();
        s
    }

    #[test]
    fn captions_and_tags_parse_from_json_fenced_json_or_prose() {
        let (c, t) =
            parse_caption(r##"{"caption":"A red door.","tags":["Door","#red","door","a,b","x"]}"##);
        assert_eq!(
            (c.as_str(), t),
            (
                "A red door.",
                vec!["door".to_string(), "red".into(), "x".into()]
            )
        );
        let (c, t) = parse_caption("```json\n{\"caption\":\"Cat.\",\"tags\":[\"cat\"]}\n```");
        assert_eq!((c.as_str(), t), ("Cat.", vec!["cat".to_string()]));
        let (c, t) = parse_caption("  A plain sentence about a beach. ");
        assert_eq!(
            (c.as_str(), t.len()),
            ("A plain sentence about a beach.", 0)
        );
        let many = format!(
            "{{\"tags\":[{}]}}",
            (0..20)
                .map(|i| format!("\"t{i}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(parse_caption(&many).1.len(), MAX_TAGS);
    }

    #[test]
    fn images_are_scaled_down_and_sent_as_jpeg() {
        let tmp = tempfile::tempdir().unwrap();
        let big = png(tmp.path(), "big.png", 3000, 1500);
        let jpeg = prepare_image(&big).unwrap();
        let img = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((img.width(), img.height()), (1280, 640));
        assert_eq!(&jpeg[..2], &[0xff, 0xd8], "JPEG");
        let small = png(tmp.path(), "small.png", 100, 50);
        assert_eq!(
            image::load_from_memory(&prepare_image(&small).unwrap())
                .unwrap()
                .width(),
            100,
            "small images are not enlarged"
        );
        assert!(prepare_image(&tmp.path().join("missing.png")).is_err());
        let junk = tmp.path().join("x.jpg");
        std::fs::write(&junk, b"not an image").unwrap();
        assert!(
            prepare_image(&junk)
                .unwrap_err()
                .contains("cannot read this image format")
        );
    }

    #[test]
    fn only_images_the_app_can_decode_are_describable() {
        for ok in ["jpg", "JPEG", ".png", "webp", "gif", "tiff"] {
            assert!(is_describable_ext(ok), "{ok}");
        }
        for no in ["mp4", "pdf", "heic", "psd", ""] {
            assert!(!is_describable_ext(no), "{no}");
        }
    }

    #[test]
    fn no_vision_model_means_nothing_is_sent() {
        let mut s = DesktopState::default();
        let said = request_caption(&mut s, ItemId(1), CaptionSource::Inspector);
        assert!(
            said.contains("No vision model is chosen")
                && s.status_toast
                    .as_deref()
                    .unwrap()
                    .contains("Pick a vision model")
        );
        assert!(s.caption_confirm().is_none());
    }

    #[test]
    fn a_remote_vision_model_asks_before_anything_is_sent() {
        let mut s = state_with_vision("https://api.openai.com/v1", "openai");
        s.status_toast = None;
        let id = ItemId(5);
        let said = ask_for(&mut s, id, "jpg", CaptionSource::Assistant);
        assert!(
            said.contains("api.openai.com") && said.contains("Nothing has been sent"),
            "{said}"
        );
        let confirm = s.caption_confirm().cloned().unwrap();
        assert_eq!(
            (confirm.item, confirm.host.as_str()),
            (id, "api.openai.com")
        );
        assert!(
            s.assistant_messages
                .last()
                .unwrap()
                .content
                .contains("I would send a copy of it to api.openai.com"),
            "the assistant says so before sending"
        );
        assert!(
            !s.caption_busy(id) && s.caption_result(id).is_none(),
            "no request was made"
        );
        s.cancel_caption_confirm();
        assert!(s.caption_confirm().is_none() && s.caption_result(id).is_none());
    }

    fn blank_item(id: ItemId) -> phoenix_core::Item {
        use phoenix_core::{ContentRating, EagleId, MediaKind};
        phoenix_core::Item {
            id,
            eagle_id: EagleId("EAGLEID0000000".to_string()),
            name: "n".to_string(),
            ext: "jpg".to_string(),
            kind: MediaKind::Image,
            size_bytes: 1,
            width: 1,
            height: 1,
            duration_ms: None,
            created_at_ms: 0,
            modified_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Safe,
            favourite: false,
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
        }
    }

    /// Registers an item with `ext` so `request_caption` can look it up.
    fn ask_for(s: &mut DesktopState, id: ItemId, ext: &str, source: CaptionSource) -> String {
        s.selected_item = Some(id);
        let mut detail = blank_item(id);
        detail.ext = ext.to_string();
        s.selected_item_detail = Some(detail);
        request_caption(s, id, source)
    }

    #[test]
    fn a_confirmed_description_sends_a_scaled_jpeg_to_the_chosen_account_only() {
        let tmp = tempfile::tempdir().unwrap();
        let file = png(tmp.path(), "a.png", 2400, 1200);
        let content = r##"{"caption":"A red field.","tags":["red","field"]}"##;
        let (base, server) = serve_once(&reply(content));
        // Loopback is "this computer": no confirmation, the image goes straight to it.
        let mut s = state_with_vision(&base, "llamacpp");
        let id = ItemId(9);
        s.item_media_paths.insert(id, (file, 0));
        let said = ask_for(&mut s, id, "png", CaptionSource::Inspector);
        let request = server.join().unwrap();
        assert!(said.contains("on this computer"), "{said}");
        assert!(
            request.contains("data:image/jpeg;base64,"),
            "{}",
            &request[..200.min(request.len())]
        );
        assert!(
            !request.contains("data:image/png"),
            "only the scaled JPEG copy is sent"
        );
        assert!(request.contains(r#""model":"vl""#));
        let entry = s.caption_result(id).unwrap().unwrap();
        assert_eq!(
            (entry.caption.as_str(), entry.tags.clone()),
            ("A red field.", vec!["red".to_string(), "field".into()])
        );
        assert_eq!(entry.by, "Vision Co · vl");
        assert!(!s.caption_busy(id));
    }

    #[test]
    fn a_remote_confirmation_cannot_be_reused_after_switching_endpoint_or_model() {
        let tmp = tempfile::tempdir().unwrap();
        let file = png(tmp.path(), "a.png", 64, 64);
        let mut s = state_with_vision("https://vision.example.test/v1", "custom");
        let id = ItemId(3);
        s.item_media_paths.insert(id, (file, 0));
        ask_for(&mut s, id, "png", CaptionSource::Inspector);
        assert!(s.caption_confirm().is_some());
        s.cancel_caption_confirm();
        assert!(s.caption_result(id).is_none(), "declined: nothing sent");
        ask_for(&mut s, id, "png", CaptionSource::Inspector);
        s.prefs.ai_models.providers[0].base_url = "https://other.example.test/v1".into();
        s.confirm_caption();
        assert!(s.caption_result(id).is_none());
        assert!(s.caption_confirm().is_none());
        ask_for(&mut s, id, "png", CaptionSource::Inspector);
        s.prefs.ai_models.default_vision.as_mut().unwrap().model = "another-model".into();
        s.confirm_caption();
        assert!(s.caption_result(id).is_none());
        assert!(s.status_toast.as_deref().unwrap().contains("changed"));
    }

    #[test]
    fn failures_land_in_the_inspector_in_words_without_the_key() {
        let tmp = tempfile::tempdir().unwrap();
        let file = png(tmp.path(), "a.png", 32, 32);
        let mut s = state_with_vision("http://127.0.0.1:9/v1", "llamacpp");
        let id = ItemId(4);
        s.item_media_paths.insert(id, (file, 0));
        ask_for(&mut s, id, "png", CaptionSource::Inspector);
        let err = s.caption_result(id).unwrap().unwrap_err();
        assert!(
            err.contains("Could not reach Vision Co") && !err.contains(KEY),
            "{err}"
        );
        // An unreadable file never reaches the network.
        let junk = tmp.path().join("b.jpg");
        std::fs::write(&junk, b"nope").unwrap();
        let id2 = ItemId(5);
        s.item_media_paths.insert(id2, (junk, 0));
        ask_for(&mut s, id2, "jpg", CaptionSource::Inspector);
        assert!(
            s.caption_result(id2)
                .unwrap()
                .unwrap_err()
                .contains("cannot read this image format")
        );
    }

    #[test]
    fn video_and_unknown_items_are_not_described() {
        let mut s = state_with_vision("http://127.0.0.1:9/v1", "llamacpp");
        let said = ask_for(&mut s, ItemId(1), "mp4", CaptionSource::Assistant);
        assert!(said.contains("not an image"), "{said}");
        assert!(s.caption_confirm().is_none() && !s.caption_busy(ItemId(1)));
    }

    #[test]
    fn explanations_cover_the_common_failures() {
        assert!(explain("unauthorized: 401", "Acme", "m").contains("did not accept the API key"));
        assert!(explain("the provider answered 429", "Acme", "m").contains("too many requests"));
        assert!(
            explain("the provider answered 404: model not found", "Acme", "vl").contains("“vl”")
        );
        assert!(explain("weird", "Acme", "m").contains("could not describe"));
    }
}
