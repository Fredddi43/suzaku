//! Video scrub-preview and frame-capture HTTP endpoints:
//! - `GET /api/item/scrubPreview?id=<id>&atMs=<ms>`
//! - `POST /api/item/captureFrame` `{ id, positionMs, mode: "thumbnail" | "newItem" }`
//!
//! Both routes enforce bearer authentication (accepting both desktop and paired mobile tokens),
//! password-locked folder guards (`lookup_media` / `folder_lock_snapshot`), canonical path
//! containment, and a bounded concurrent `ffmpeg` semaphore (`state.ffmpeg_frame`) with short
//! timeouts. Scrub previews live only in the bounded in-memory LRU [`ScrubPreviewCache`] and
//! never touch disk; password-protected items additionally carry `Cache-Control: no-store`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use phoenix_core::{EagleId, Item, ItemId, MediaKind, PhoenixError};
use phoenix_db::items::{ItemMedia, ItemRepository};
use phoenix_media::ingest::probe_image;
use phoenix_media::video::{FfmpegVideoPipeline, quantize_scrub_ms};
use rusqlite::OptionalExtension as _;
use serde_json::{Value, json};

use crate::api::{
    ApiError, current_session_id, ensure_folder_unlocked, ensure_item_unlocked, finish_write,
    item_id_from_json, item_json_by_id, lock_db, lookup_media, lookup_media_with_protection,
    now_ms, read_db, require_writable, spawn_blocking_with_caller, storage, success, upload_root,
};
use crate::render_cache::{FlightRole, FlightWaitOutcome};
use crate::state::DaemonState;

/// Maximum times a single-flight follower retries if the leader aborts unexpectedly.
const MAX_SCRUB_FLIGHT_RETRIES: usize = 4;

/// Clonable error propagated across [`crate::render_cache::SingleFlight`] followers for
/// non-protected scrub previews.
#[derive(Clone, Debug)]
pub(crate) enum ScrubFailure {
    Busy {
        message: &'static str,
        retry_after: &'static str,
    },
    Unsupported(String),
    Unprocessable(String),
    Internal(String),
}

impl ScrubFailure {
    fn from_ffmpeg(error: PhoenixError) -> Self {
        match error {
            PhoenixError::Unsupported(msg) => Self::Unsupported(msg),
            PhoenixError::InvalidInput(msg) | PhoenixError::Protocol(msg) => {
                Self::Unprocessable(msg)
            }
            other => Self::Internal(format!("video frame extraction failed: {other}")),
        }
    }

    fn into_response(self) -> Response {
        match self {
            Self::Busy {
                message,
                retry_after,
            } => service_unavailable_retry_after(message, retry_after),
            Self::Unsupported(msg) => {
                ApiError::new(StatusCode::SERVICE_UNAVAILABLE, msg).into_response()
            }
            Self::Unprocessable(msg) => {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, msg).into_response()
            }
            Self::Internal(msg) => ApiError::internal(msg).into_response(),
        }
    }
}

/// Flips the shared cancellation flag when dropped (for example, when the HTTP client disconnects
/// mid-request), prompting any in-flight `ffmpeg` child process to be killed and reaped promptly.
struct CancelOnDrop(Arc<AtomicBool>);

impl CancelOnDrop {
    fn new() -> (Self, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        (Self(Arc::clone(&flag)), flag)
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Bucket granularity for `GET /api/item/scrubPreview` cache keys (1 second).
pub(crate) const SCRUB_BUCKET_MS: u64 = 1_000;
/// Maximum edge (pixels) for compact scrub-preview JPEG frames.
const SCRUB_PREVIEW_MAX_EDGE: u32 = 320;
/// Timeout waiting to acquire an `ffmpeg` permit for a scrub preview.
const SCRUB_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// Per-frame `ffmpeg` decode timeout for scrub previews.
const SCRUB_DECODE_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout waiting to acquire an `ffmpeg` permit for a full-quality frame capture.
const CAPTURE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-frame `ffmpeg` decode timeout for full-quality frame capture.
const CAPTURE_DECODE_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound on requested timestamps when a video has no recorded duration (24 h).
const UNKNOWN_DURATION_CAP_MS: u64 = 24 * 60 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureMode {
    Thumbnail,
    NewItem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CaptureRequest {
    id: String,
    position_ms: u64,
    mode: CaptureMode,
}

enum ScrubPlan {
    NotModified {
        etag: String,
        protected: bool,
    },
    Cached {
        etag: String,
        protected: bool,
        bytes: Arc<[u8]>,
    },
    Extract {
        item_id: ItemId,
        path: PathBuf,
        etag: String,
        cache_key: String,
        bucket_ms: u64,
        protected: bool,
    },
}

fn service_unavailable_retry_after(message: &str, retry_after_secs: &'static str) -> Response {
    let mut resp = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, message).into_response();
    resp.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(retry_after_secs),
    );
    resp
}

fn map_ffmpeg_error(error: PhoenixError) -> ApiError {
    match error {
        PhoenixError::Unsupported(msg) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, msg),
        PhoenixError::InvalidInput(msg) | PhoenixError::Protocol(msg) => {
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, msg)
        }
        other => ApiError::internal(format!("video frame extraction failed: {other}")),
    }
}

fn parse_non_negative_ms_str(raw: &str) -> Result<u64, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("atMs must be a non-negative number"));
    }
    if let Ok(ms) = trimmed.parse::<u64>() {
        return Ok(ms);
    }
    let parsed = trimmed
        .parse::<f64>()
        .map_err(|_| ApiError::bad_request("atMs must be a non-negative number"))?;
    if !parsed.is_finite() || parsed < 0.0 || parsed > u64::MAX as f64 {
        return Err(ApiError::bad_request("atMs must be a non-negative number"));
    }
    Ok(parsed.round() as u64)
}

fn parse_capture_request(body: &Value) -> Result<CaptureRequest, ApiError> {
    let id = item_id_from_json(body).ok_or_else(|| ApiError::bad_request("missing item id"))?;
    let position_val = body
        .get("positionMs")
        .ok_or_else(|| ApiError::bad_request("positionMs is required"))?;
    let position_ms = if let Some(ms) = position_val.as_u64() {
        ms
    } else if let Some(ms) = position_val.as_f64() {
        if !ms.is_finite() || ms < 0.0 || ms > u64::MAX as f64 {
            return Err(ApiError::bad_request(
                "positionMs must be a non-negative number",
            ));
        }
        ms.round() as u64
    } else {
        return Err(ApiError::bad_request(
            "positionMs must be a non-negative number",
        ));
    };
    let mode_str = body
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("mode must be \"thumbnail\" or \"newItem\""))?;
    let mode = match mode_str {
        "thumbnail" => CaptureMode::Thumbnail,
        "newItem" => CaptureMode::NewItem,
        _ => {
            return Err(ApiError::bad_request(
                "mode must be \"thumbnail\" or \"newItem\"",
            ));
        }
    };
    Ok(CaptureRequest {
        id,
        position_ms,
        mode,
    })
}

/// Resolves the canonical video original inside `dirs`, enforcing directory containment.
fn resolve_canonical_original(media: &ItemMedia, dirs: &[PathBuf]) -> Result<PathBuf, ApiError> {
    for info_dir in dirs {
        let Some(path) = crate::original::find_original(info_dir, media) else {
            continue;
        };
        let canonical = path
            .canonicalize()
            .map_err(|_| ApiError::not_found("original file not found"))?;
        if !canonical.starts_with(info_dir) {
            return Err(ApiError::forbidden("original escapes the item directory"));
        }
        return Ok(canonical);
    }
    Err(ApiError::not_found("original file not found"))
}

/// Reads an item's optional `duration_ms`.
fn read_video_duration(state: &DaemonState, item_id: ItemId) -> Result<Option<u64>, ApiError> {
    let db = read_db(state)?;
    let duration_raw: Option<i64> = db
        .conn()
        .query_row(
            "SELECT duration_ms FROM items WHERE id = ?1",
            [i64::from(item_id.0)],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| ApiError::internal(format!("read video duration: {err}")))?
        .flatten();
    Ok(duration_raw.and_then(|v| u64::try_from(v).ok()))
}

fn build_scrub_response(
    status: StatusCode,
    etag: &str,
    protected: bool,
    body: Option<Arc<[u8]>>,
) -> Response {
    let mut response = match body {
        Some(bytes) => (status, Bytes::from_owner(bytes)).into_response(),
        None => status.into_response(),
    };
    let headers = response.headers_mut();
    if status == StatusCode::OK {
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    }
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    let cache_control = if protected {
        "no-store"
    } else {
        "private, max-age=3600"
    };
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    crate::original::harden(headers, false);
    response
}

/// `GET /api/item/scrubPreview?id=<id>&atMs=<ms>` — returns a compact JPEG video frame at the
/// nearest quantized timestamp bucket with bounded in-memory LRU caching and bounded `ffmpeg`
/// concurrency.
pub async fn scrub_preview(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(raw) = params
        .get("id")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    else {
        return ApiError::bad_request("missing id").into_response();
    };
    let at_ms = match params.get("atMs") {
        Some(val) => match parse_non_negative_ms_str(val) {
            Ok(ms) => ms,
            Err(err) => return err.into_response(),
        },
        None => 0,
    };
    let if_none_match: Vec<HeaderValue> = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();

    let prep_state = state.clone();
    let prep = spawn_blocking_with_caller(move || -> Result<ScrubPlan, ApiError> {
        let (media, dirs, protected) = lookup_media_with_protection(&prep_state, &raw)?;
        if media.kind != MediaKind::Video {
            return Err(ApiError::bad_request("item is not a video"));
        }
        let duration_ms = read_video_duration(&prep_state, media.id)?;
        let path = resolve_canonical_original(&media, &dirs)?;
        let meta = std::fs::metadata(&path)
            .map_err(|err| ApiError::internal(format!("stat video: {err}")))?;
        let base_etag = crate::original::file_etag(&meta);
        let bucket_ms = quantize_scrub_ms(at_ms, duration_ms, SCRUB_BUCKET_MS);
        let etag = format!("\"{}-scrub-{bucket_ms}\"", base_etag.trim_matches('"'));
        let cache_key = format!(
            "{}|{}|{base_etag}|{bucket_ms}|{SCRUB_PREVIEW_MAX_EDGE}",
            media.id.0,
            path.display()
        );

        if !protected
            && if_none_match
                .iter()
                .any(|value| crate::original::etag_matches(value, &etag))
        {
            return Ok(ScrubPlan::NotModified { etag, protected });
        }

        if !protected
            && let Some(hit) = prep_state
                .scrub_preview_cache
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .get(&cache_key)
        {
            return Ok(ScrubPlan::Cached {
                etag,
                protected,
                bytes: hit,
            });
        }

        Ok(ScrubPlan::Extract {
            item_id: media.id,
            path,
            etag,
            cache_key,
            bucket_ms,
            protected,
        })
    })
    .await;

    let (item_id, path, etag, cache_key, bucket_ms, protected) = match prep {
        Ok(Ok(ScrubPlan::NotModified { etag, protected })) => {
            return build_scrub_response(StatusCode::NOT_MODIFIED, &etag, protected, None);
        }
        Ok(Ok(ScrubPlan::Cached {
            etag,
            protected,
            bytes,
        })) => {
            return build_scrub_response(StatusCode::OK, &etag, protected, Some(bytes));
        }
        Ok(Ok(ScrubPlan::Extract {
            item_id,
            path,
            etag,
            cache_key,
            bucket_ms,
            protected,
        })) => (item_id, path, etag, cache_key, bucket_ms, protected),
        Ok(Err(err)) => return err.into_response(),
        Err(err) => {
            return ApiError::internal(format!("api worker failed: {err}")).into_response();
        }
    };

    if protected {
        // Privacy invariant: password-protected items strictly bypass both `scrub_preview_cache`
        // and `scrub_preview_flight` so decoded frames are never shared across callers or cached.
        let (_cancel_guard, cancelled) = CancelOnDrop::new();
        let permit = match tokio::time::timeout(
            SCRUB_ACQUIRE_TIMEOUT,
            state.ffmpeg_frame.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return ApiError::internal("ffmpeg semaphore closed").into_response(),
            Err(_) => {
                return service_unavailable_retry_after(
                    "video frame extractor busy; retry shortly",
                    "2",
                );
            }
        };

        let extract_state = state.clone();
        let etag_out = etag.clone();
        let work = move || -> Result<Arc<[u8]>, ApiError> {
            let session_id = current_session_id();
            {
                let db = read_db(&extract_state)?;
                ensure_item_unlocked(&extract_state, &db, session_id, item_id)?;
            }
            let seek_secs = bucket_ms as f64 / 1_000.0;
            let jpeg = {
                let _permit = permit;
                FfmpegVideoPipeline::new()
                    .extract_frame_jpeg_cancellable(
                        &path,
                        seek_secs,
                        SCRUB_PREVIEW_MAX_EDGE,
                        SCRUB_DECODE_TIMEOUT,
                        &|| cancelled.load(Ordering::Acquire),
                    )
                    .map_err(map_ffmpeg_error)?
            };
            // Re-verify folder unlock after decoding so a concurrent re-lock never returns bytes.
            {
                let db = read_db(&extract_state)?;
                ensure_item_unlocked(&extract_state, &db, session_id, item_id)?;
            }
            Ok(Arc::from(jpeg))
        };

        return match spawn_blocking_with_caller(work).await {
            Ok(Ok(bytes)) => build_scrub_response(StatusCode::OK, &etag_out, true, Some(bytes)),
            Ok(Err(err)) => err.into_response(),
            Err(err) => ApiError::internal(format!("api worker failed: {err}")).into_response(),
        };
    }

    let seek_secs = bucket_ms as f64 / 1_000.0;
    match scrub_preview_coalesced(&state, cache_key, move || {
        FfmpegVideoPipeline::new()
            .extract_frame_jpeg_cancellable(
                &path,
                seek_secs,
                SCRUB_PREVIEW_MAX_EDGE,
                SCRUB_DECODE_TIMEOUT,
                // Shared single-flight leader: do not tie extraction cancellation to the leader's
                // HTTP connection so a disconnecting leader does not abort waiting followers.
                &|| false,
            )
            .map_err(ScrubFailure::from_ffmpeg)
    })
    .await
    {
        Ok(bytes) => build_scrub_response(StatusCode::OK, &etag, false, Some(bytes)),
        Err(err) => err.into_response(),
    }
}

/// Coalesces concurrent identical **non-protected** scrub-preview extractions through
/// `state.scrub_preview_flight` so duplicate requests for the same `(item, bucket, size)` share a
/// single `ffmpeg_frame` permit and `ffmpeg` subprocess. Releases the `ffmpeg_frame` permit
/// immediately after extraction finishes (before updating the cache or broadcasting to followers).
async fn scrub_preview_coalesced<F>(
    state: &DaemonState,
    cache_key: String,
    extract: F,
) -> Result<Arc<[u8]>, ScrubFailure>
where
    F: FnOnce() -> Result<Vec<u8>, ScrubFailure> + Send + 'static,
{
    let mut extract_opt = Some(extract);
    for _ in 0..MAX_SCRUB_FLIGHT_RETRIES {
        if let Some(hit) = state
            .scrub_preview_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cache_key)
        {
            return Ok(hit);
        }

        match state.scrub_preview_flight.begin(cache_key.clone()) {
            FlightRole::Follower(waiter) => match waiter.wait().await {
                FlightWaitOutcome::Ready(result) => return result,
                FlightWaitOutcome::Aborted => continue,
            },
            FlightRole::Leader(guard) => {
                if let Some(hit) = state
                    .scrub_preview_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&cache_key)
                {
                    guard.finish(Ok(Arc::clone(&hit)));
                    return Ok(hit);
                }

                let permit = match tokio::time::timeout(
                    SCRUB_ACQUIRE_TIMEOUT,
                    state.ffmpeg_frame.clone().acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        let err = ScrubFailure::Internal("ffmpeg semaphore closed".to_string());
                        guard.finish(Err(err.clone()));
                        return Err(err);
                    }
                    Err(_) => {
                        let err = ScrubFailure::Busy {
                            message: "video frame extractor busy; retry shortly",
                            retry_after: "2",
                        };
                        guard.finish(Err(err.clone()));
                        return Err(err);
                    }
                };

                if let Some(hit) = state
                    .scrub_preview_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&cache_key)
                {
                    drop(permit);
                    guard.finish(Ok(Arc::clone(&hit)));
                    return Ok(hit);
                }

                let extract_fn = extract_opt
                    .take()
                    .expect("single-flight leader consumes extract closure once");
                let cache = Arc::clone(&state.scrub_preview_cache);
                let key = cache_key.clone();

                let join = spawn_blocking_with_caller(move || {
                    let extracted = extract_fn();
                    // Release the shared ffmpeg permit immediately after ffmpeg finishes,
                    // before updating the in-memory cache or waking followers.
                    drop(permit);
                    let outcome: Result<Arc<[u8]>, ScrubFailure> = extracted.map(Arc::from);
                    if let Ok(ref shared) = outcome {
                        cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(key, Arc::clone(shared));
                    }
                    guard.finish(outcome.clone());
                    outcome
                })
                .await;

                return match join {
                    Ok(result) => result,
                    Err(err) => Err(ScrubFailure::Internal(format!("api worker failed: {err}"))),
                };
            }
        }
    }

    Err(ScrubFailure::Busy {
        message: "video frame extractor busy; retry shortly",
        retry_after: "2",
    })
}

/// Maximum UTF-8 byte length of the captured item stem so `{stem}_thumbnail.webp` always fits
/// well within common 255-byte filesystem filename limits.
const MAX_CAPTURE_STEM_BYTES: usize = 180;

/// Formats a safe filename stem `<video_name>_<mm-ss>` for a captured frame using
/// [`phoenix_core::sanitize_filename`] so path separators, ASCII control characters, and
/// Windows-reserved names/characters are stripped and byte length stays bounded.
pub(crate) fn format_capture_stem(video_name: &str, fallback_id: &str, position_ms: u64) -> String {
    let total_secs = position_ms / 1_000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    let suffix = format!("_{mins:02}-{secs:02}");
    let max_base_bytes = MAX_CAPTURE_STEM_BYTES.saturating_sub(suffix.len()).max(1);

    let sanitized = phoenix_core::sanitize_filename(video_name)
        .or_else(|| phoenix_core::sanitize_filename(fallback_id))
        .unwrap_or_else(|| "frame".to_string());

    let mut base = String::new();
    for ch in sanitized.chars() {
        if base.len() + ch.len_utf8() > max_base_bytes {
            break;
        }
        base.push(ch);
    }
    let base = base.trim_end_matches(['.', ' ']);
    let base = if base.is_empty() { "frame" } else { base };
    format!("{base}{suffix}")
}

fn new_eagle_id() -> Result<String, ApiError> {
    let mut bytes = [0u8; 5];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| ApiError::internal(format!("CSPRNG failed: {error}")))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
    Ok(phoenix_core::eagle_style_id(now, &bytes))
}

fn persist_captured_frame_item(
    state: &DaemonState,
    source_raw: &str,
    source_id: ItemId,
    clamped_ms: u64,
    png_bytes: &[u8],
    decoded: &image::DynamicImage,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let data_dir = upload_root(state)?;
    let uploads_dir = data_dir.join("uploads");
    phoenix_db::layout::require_plain(&uploads_dir)
        .map_err(|_| ApiError::forbidden("uploads directory must not be a symlink"))?;
    std::fs::create_dir_all(&uploads_dir)
        .map_err(|err| ApiError::internal(format!("create uploads dir: {err}")))?;
    let canon_uploads = uploads_dir
        .canonicalize()
        .map_err(|err| ApiError::internal(format!("canonicalize uploads dir: {err}")))?;

    // Probe and hash before taking the writer lock.
    let probe = probe_image(decoded);
    let hash = phoenix_media::hash::blake3_bytes(png_bytes);

    let session_id = current_session_id();
    // Read source metadata snapshot under a reader before writing disk files.
    let source_snapshot = {
        let db = read_db(state)?;
        ensure_item_unlocked(state, &db, session_id, source_id)?;
        db.get_item(source_id)
            .map_err(storage)?
            .ok_or_else(|| ApiError::not_found(format!("item {source_raw} not found")))?
    };

    let stem = format_capture_stem(
        &source_snapshot.name,
        &source_snapshot.eagle_id.0,
        clamped_ms,
    );
    let stored_name = format!("{stem}.png");
    let eagle_id = new_eagle_id()?;
    let info_dir = canon_uploads.join(format!("{eagle_id}.info"));
    phoenix_db::layout::require_plain(&info_dir)
        .map_err(|_| ApiError::forbidden("item uploads directory must not be a symlink"))?;
    std::fs::create_dir_all(&info_dir)
        .map_err(|err| ApiError::internal(format!("create capture dir: {err}")))?;
    let cleanup = |error: ApiError| {
        let _ = std::fs::remove_dir_all(&info_dir);
        error
    };
    let canon_info_dir = info_dir.canonicalize().map_err(|err| {
        cleanup(ApiError::internal(format!(
            "canonicalize capture dir: {err}"
        )))
    })?;
    if !canon_info_dir.starts_with(&canon_uploads) {
        return Err(cleanup(ApiError::forbidden(
            "item uploads directory escapes the uploads root",
        )));
    }

    let original_path = canon_info_dir.join(&stored_name);
    std::fs::write(&original_path, png_bytes)
        .map_err(|err| cleanup(ApiError::internal(format!("write captured frame: {err}"))))?;
    if let Some(thumb) = &probe.thumb {
        let thumb_path = canon_info_dir.join(format!("{stem}_thumbnail.{}", thumb.ext));
        std::fs::write(&thumb_path, &thumb.bytes).map_err(|err| {
            cleanup(ApiError::internal(format!(
                "write captured thumbnail: {err}"
            )))
        })?;
    }

    // Writer critical section: re-verify writeability and lock state before inserting.
    let mut db = lock_db(state).map_err(cleanup)?;
    require_writable(state).map_err(cleanup)?;
    ensure_item_unlocked(state, &db, session_id, source_id).map_err(cleanup)?;
    let source_item = db
        .get_item(source_id)
        .map_err(storage)
        .map_err(cleanup)?
        .ok_or_else(|| cleanup(ApiError::not_found(format!("item {source_raw} not found"))))?;
    for &fid in &source_item.folders {
        ensure_folder_unlocked(state, &db, session_id, fid).map_err(cleanup)?;
    }

    let timestamp = phoenix_db::items::next_item_stamp(db.conn(), now_ms())
        .map_err(storage)
        .map_err(cleanup)?;
    let new_item = Item {
        id: ItemId(0),
        eagle_id: EagleId(eagle_id),
        name: stem,
        ext: "png".to_string(),
        kind: MediaKind::Image,
        size_bytes: png_bytes.len() as u64,
        width: probe.width,
        height: probe.height,
        duration_ms: None,
        created_at_ms: timestamp,
        modified_at_ms: timestamp,
        rating: 0,
        content_rating: source_item.content_rating,
        favourite: false,
        seen: false,
        trashed_at_ms: None,
        url: source_item.url.clone(),
        annotation: None,
        blake3_hash: Some(hash),
        phash: probe.phash,
        thumbhash: None,
        folders: source_item.folders.clone(),
        tags: source_item.tags.clone(),
        palettes: probe.palettes,
        eagle_extra_json: None,
    };

    let numeric = phoenix_db::items::insert_item_allocating_id(&mut db, &new_item)
        .map_err(storage)
        .map_err(cleanup)?
        .0;
    let mut json = item_json_by_id(&db, numeric).map_err(cleanup)?;
    finish_write(state, db).map_err(cleanup)?;
    json["mode"] = Value::String("newItem".to_string());
    json["positionMs"] = json!(clamped_ms);
    json["sourceId"] = Value::String(source_item.eagle_id.0);
    Ok(json)
}

/// `POST /api/item/captureFrame` `{ id, positionMs, mode: "thumbnail" | "newItem" }`.
///
/// Extracts a full-quality PNG frame from the target video at `positionMs`.
/// - `mode == "thumbnail"` applies the frame via the custom thumbnail pipeline
///   (`media_refresh::apply_custom_thumbnail_image`), preserving adopted originals and never
///   overwriting `*_thumbnail.*` originals.
/// - `mode == "newItem"` inserts a new PNG image item named `<video_name>_<mm-ss>.png` inheriting
///   the source video's folders, tags, and URL.
pub async fn capture_frame(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    let req = match parse_capture_request(&body) {
        Ok(req) => req,
        Err(err) => return err.into_response(),
    };

    let prep_state = state.clone();
    let prep_id = req.id.clone();
    let prep =
        spawn_blocking_with_caller(move || -> Result<(ItemMedia, PathBuf, u64), ApiError> {
            require_writable(&prep_state)?;
            let (media, dirs) = lookup_media(&prep_state, &prep_id)?;
            if media.kind != MediaKind::Video {
                return Err(ApiError::bad_request("item is not a video"));
            }
            // Fail fast if uploads are unavailable/forbidden before spawning ffmpeg.
            let _ = upload_root(&prep_state)?;
            let duration_ms = read_video_duration(&prep_state, media.id)?;
            let path = resolve_canonical_original(&media, &dirs)?;
            let cap_ms = match duration_ms {
                Some(duration) if duration > 0 => duration,
                _ => UNKNOWN_DURATION_CAP_MS,
            };
            let clamped_ms = req.position_ms.min(cap_ms);
            Ok((media, path, clamped_ms))
        })
        .await;

    let (media, path, clamped_ms) = match prep {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => return err.into_response(),
        Err(err) => {
            return ApiError::internal(format!("api worker failed: {err}")).into_response();
        }
    };

    let (_cancel_guard, cancelled) = CancelOnDrop::new();

    let permit = match tokio::time::timeout(
        CAPTURE_ACQUIRE_TIMEOUT,
        state.ffmpeg_frame.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => return ApiError::internal("ffmpeg semaphore closed").into_response(),
        Err(_) => {
            return service_unavailable_retry_after(
                "video frame extractor busy; retry shortly",
                "2",
            );
        }
    };

    let work_state = state.clone();
    let work_id = req.id;
    let mode = req.mode;
    let work = move || -> Result<Value, ApiError> {
        let seek_secs = clamped_ms as f64 / 1_000.0;
        let png_bytes = {
            let _permit = permit;
            FfmpegVideoPipeline::new()
                .extract_frame_png_cancellable(&path, seek_secs, CAPTURE_DECODE_TIMEOUT, &|| {
                    cancelled.load(Ordering::Acquire)
                })
                .map_err(map_ffmpeg_error)?
        };
        // `ffmpeg_frame` permit is released as soon as ffmpeg exits — before PNG decoding,
        // image probing, disk writes, and acquiring the SQLite writer lock.
        let decoded = image::load_from_memory_with_format(&png_bytes, image::ImageFormat::Png)
            .map_err(|err| {
                ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("captured frame is not a valid PNG: {err}"),
                )
            })?;
        match mode {
            CaptureMode::Thumbnail => {
                let mut result = crate::media_refresh::apply_custom_thumbnail_image(
                    &work_state,
                    &work_id,
                    &decoded,
                )?;
                result["mode"] = Value::String("thumbnail".to_string());
                result["positionMs"] = json!(clamped_ms);
                Ok(result)
            }
            CaptureMode::NewItem => persist_captured_frame_item(
                &work_state,
                &work_id,
                media.id,
                clamped_ms,
                &png_bytes,
                &decoded,
            ),
        }
    };

    match spawn_blocking_with_caller(work).await {
        Ok(Ok(data)) => success(data).into_response(),
        Ok(Err(err)) => err.into_response(),
        Err(err) => ApiError::internal(format!("api worker failed: {err}")).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use argon2::password_hash::{PasswordHasher as _, SaltString};
    use phoenix_core::{ContentRating, Folder, FolderId, Provenance, Tag, TagAssignment, TagId};
    use phoenix_db::folders::FolderRepository;
    use phoenix_db::items::ItemRepository;
    use phoenix_db::tags::TagRepository;

    use super::*;
    use crate::http::{RouterOptions, build_router_with_options};
    use crate::state::ScrubPreviewCache;

    fn hash_test_password(plain: &str) -> String {
        let salt = SaltString::encode_b64(b"0123456789abcdef").expect("salt");
        let params = argon2::Params::new(1024, 1, 1, None).expect("argon2 params");
        argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password(plain.as_bytes(), &salt)
            .expect("hash password")
            .to_string()
    }

    fn make_folder(id: u32, eagle_id: &str, name: &str, password_phc: Option<&str>) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: Some(EagleId(eagle_id.to_string())),
            parent_id: None,
            name: name.to_string(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 1_700_000_000_000,
            sort_order: id as i32,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: password_phc.map(|phc| json!({ "password": phc }).to_string()),
        }
    }

    async fn spawn_router(app: axum::Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve");
        });
        addr
    }

    fn generate_test_mp4(path: &Path) -> bool {
        let ok = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=25",
                "-t",
                "3",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ok && path.is_file()
    }

    fn make_item(
        id: u32,
        eagle_id: &str,
        name: &str,
        ext: &str,
        kind: MediaKind,
        duration_ms: Option<u64>,
    ) -> Item {
        Item {
            id: ItemId(id),
            eagle_id: EagleId(eagle_id.to_string()),
            name: name.to_string(),
            ext: ext.to_string(),
            kind,
            size_bytes: 1024,
            width: 160,
            height: 120,
            duration_ms,
            created_at_ms: 1_700_000_000_000,
            modified_at_ms: 1_700_000_000_000,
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
            folders: Vec::new(),
            tags: Vec::new(),
            palettes: Vec::new(),
            eagle_extra_json: None,
        }
    }

    async fn send(
        addr: SocketAddr,
        method: &str,
        path_and_query: &str,
        token: Option<&str>,
        body: Option<Value>,
        extra_headers: &[(&str, &str)],
    ) -> (StatusCode, reqwest::header::HeaderMap, Vec<u8>) {
        let client = reqwest::Client::new();
        let url = format!("http://{addr}{path_and_query}");
        let mut req = match method {
            "GET" => client.get(&url),
            "POST" => client.post(&url),
            "OPTIONS" => client.request(reqwest::Method::OPTIONS, &url),
            other => panic!("unsupported test method {other}"),
        };
        if let Some(tok) = token {
            req = req.header("authorization", format!("Bearer {tok}"));
        }
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        if let Some(json_body) = body {
            req = req.json(&json_body);
        }
        let resp = req.send().await.expect("send request");
        let status = StatusCode::from_u16(resp.status().as_u16()).expect("status");
        let headers = resp.headers().clone();
        let bytes = resp.bytes().await.expect("read body").to_vec();
        (status, headers, bytes)
    }

    #[test]
    fn scrub_preview_cache_enforces_lru_entry_and_byte_limits() {
        let mut cache = ScrubPreviewCache::with_limits(3, 10);
        // Oversized entry is skipped without evicting existing items.
        cache.insert("a".into(), Arc::from(vec![1u8; 4]));
        cache.insert("too-big".into(), Arc::from(vec![9u8; 11]));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 4);

        cache.insert("b".into(), Arc::from(vec![2u8; 4]));
        // Touch "a" so "b" becomes LRU.
        assert!(cache.get("a").is_some());
        cache.insert("c".into(), Arc::from(vec![3u8; 4]));
        assert!(cache.get("b").is_none(), "b evicted by byte budget");
        assert!(cache.get("a").is_some());
        assert!(cache.get("c").is_some());
        assert_eq!(cache.total_bytes(), 8);

        // Replacing "c" updates byte accounting accurately.
        cache.insert("c".into(), Arc::from(vec![4u8; 2]));
        assert_eq!(cache.total_bytes(), 6);

        // Entry count limit (3) evicts LRU when inserting a 4th item within byte budget.
        cache.insert("d".into(), Arc::from(vec![5u8; 2]));
        assert_eq!(cache.len(), 3);
        assert!(cache.get("a").is_some()); // order: c, d, a -> c is LRU
        cache.insert("e".into(), Arc::from(vec![6u8; 2]));
        assert_eq!(cache.len(), 3);
        assert!(cache.get("c").is_none(), "c evicted by entry cap");
        assert_eq!(cache.total_bytes(), 8);
    }

    #[test]
    fn parses_ms_and_formats_capture_stem() {
        assert_eq!(parse_non_negative_ms_str("0").unwrap(), 0);
        assert_eq!(parse_non_negative_ms_str("1500").unwrap(), 1500);
        assert_eq!(parse_non_negative_ms_str("1500.6").unwrap(), 1501);
        assert!(parse_non_negative_ms_str("-1").is_err());
        assert!(parse_non_negative_ms_str("NaN").is_err());
        assert!(parse_non_negative_ms_str("abc").is_err());

        assert_eq!(
            format_capture_stem("hero clip", "E1", 65_000),
            "hero clip_01-05"
        );
        assert_eq!(
            format_capture_stem("../evil/name", "E2", 5_000),
            "name_00-05"
        );
        assert_eq!(format_capture_stem("...", "E3", 125_000), "E3_02-05");
        assert_eq!(format_capture_stem("CON", "E4", 1_000), "_CON_00-01");
        assert_eq!(
            format_capture_stem("clip\x00\x07\n\x1fname", "E5", 2_000),
            "clip____name_00-02"
        );
        let long_stem = format_capture_stem(&"é".repeat(200), "E6", 3_661_000);
        assert!(long_stem.ends_with("_61-01"));
        assert!(
            format!("{long_stem}_thumbnail.webp").len() <= 255,
            "thumbnail filename must fit within 255 bytes: {}",
            long_stem.len()
        );

        let req = parse_capture_request(&json!({
            "id": "VID001",
            "positionMs": 2300,
            "mode": "newItem"
        }))
        .unwrap();
        assert_eq!(req.id, "VID001");
        assert_eq!(req.position_ms, 2300);
        assert_eq!(req.mode, CaptureMode::NewItem);
        assert!(
            parse_capture_request(
                &json!({ "id": "VID001", "positionMs": -5, "mode": "thumbnail" })
            )
            .is_err()
        );
        assert!(
            parse_capture_request(&json!({ "id": "VID001", "positionMs": 5, "mode": "bad" }))
                .is_err()
        );
    }

    #[tokio::test]
    async fn scrub_preview_and_capture_frame_enforce_auth_locks_and_readonly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("uploads")).unwrap();
        let settings_path = tmp.path().join("desktop_settings.json");
        std::fs::write(&settings_path, r#"{"read_only_mode": false}"#).unwrap();

        let mut state = DaemonState::open_in_memory().expect("state");
        state.data_dir = Some(Arc::new(data_dir.clone()));
        state.mcp_settings = Some(Arc::new(settings_path.clone()));

        let secret_phc = hash_test_password("hunter2");
        {
            let mut db = state.db.lock().unwrap();
            db.upsert_folders_batch(&[make_folder(10, "LOCKED10", "Vault", Some(&secret_phc))])
                .unwrap();
            let mut locked_video = make_item(
                1,
                "VIDLOCKED0001",
                "secret_clip",
                "mp4",
                MediaKind::Video,
                Some(3_000),
            );
            locked_video.folders = vec![FolderId(10)];
            let public_img = make_item(2, "IMGPUBLIC0002", "photo", "png", MediaKind::Image, None);
            db.upsert_items_batch(&[locked_video, public_img]).unwrap();
        }
        state.hydrate_index().unwrap();

        let primary = "primary-desktop-token";
        let mobile = "paired-mobile-token";
        let addr = spawn_router(build_router_with_options(
            state.clone(),
            RouterOptions {
                bearer_token: Some(primary.into()),
                extra_bearer_tokens: vec![mobile.into()],
                allow_non_loopback_host: true,
                ..Default::default()
            },
        ))
        .await;

        // 0. Browser extension Origin is rejected with 403 on OPTIONS, GET scrubPreview, and POST captureFrame.
        let ext_origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";
        let (st, _, _) = send(
            addr,
            "OPTIONS",
            "/api/item/scrubPreview?id=VIDLOCKED0001&atMs=0",
            None,
            None,
            &[
                ("origin", ext_origin),
                ("access-control-request-method", "GET"),
            ],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, _, _) = send(
            addr,
            "OPTIONS",
            "/api/item/captureFrame",
            None,
            None,
            &[
                ("origin", ext_origin),
                ("access-control-request-method", "POST"),
            ],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, _, _) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=VIDLOCKED0001&atMs=0",
            Some(primary),
            None,
            &[("origin", ext_origin)],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, _, _) = send(
            addr,
            "POST",
            "/api/item/captureFrame",
            Some(primary),
            Some(json!({"id": "VIDLOCKED0001", "positionMs": 0, "mode": "thumbnail"})),
            &[("origin", ext_origin)],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // 1. Missing bearer token -> 401 on both routes.
        let (st, _, _) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=VIDLOCKED0001&atMs=0",
            None,
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        let (st, _, _) = send(
            addr,
            "POST",
            "/api/item/captureFrame",
            None,
            Some(json!({"id": "VIDLOCKED0001", "positionMs": 0, "mode": "thumbnail"})),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // 2. Locked video -> uniform 404 on scrubPreview & captureFrame (no 403-vs-404 oracle).
        let (st, _, _) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=VIDLOCKED0001&atMs=500",
            Some(mobile),
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _, _) = send(
            addr,
            "POST",
            "/api/item/captureFrame",
            Some(mobile),
            Some(json!({"id": "VIDLOCKED0001", "positionMs": 500, "mode": "newItem"})),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // 3. Non-video item -> 400 Bad Request.
        let (st, _, _) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=IMGPUBLIC0002&atMs=0",
            Some(mobile),
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, _, _) = send(
            addr,
            "POST",
            "/api/item/captureFrame",
            Some(mobile),
            Some(json!({"id": "IMGPUBLIC0002", "positionMs": 0, "mode": "thumbnail"})),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 4. Read-Only Mode -> 423 Locked on captureFrame.
        std::fs::write(&settings_path, r#"{"read_only_mode": true}"#).unwrap();
        let (st, _, _) = send(
            addr,
            "POST",
            "/api/item/captureFrame",
            Some(primary),
            Some(json!({"id": "VIDLOCKED0001", "positionMs": 0, "mode": "thumbnail"})),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::LOCKED);
    }

    #[tokio::test]
    async fn real_ffmpeg_scrub_preview_and_capture_frame_end_to_end() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().join("data");
        let adopted_lib = tmp.path().join("adopted.library");
        std::fs::create_dir_all(data_dir.join("uploads")).unwrap();
        std::fs::create_dir_all(adopted_lib.join("images")).unwrap();

        // Adopted video item directory (verify captureFrame never touches adopted originals).
        let adopted_info = adopted_lib.join("images").join("VIDPUBLIC0001.info");
        std::fs::create_dir_all(&adopted_info).unwrap();
        let video_path = adopted_info.join("hero_clip.mp4");
        if !generate_test_mp4(&video_path) {
            eprintln!(
                "skipping real_ffmpeg_scrub_preview_and_capture_frame_end_to_end: ffmpeg unavailable"
            );
            return;
        }

        // Protected video inside uploads.
        let locked_info = data_dir.join("uploads").join("VIDSECRET0002.info");
        std::fs::create_dir_all(&locked_info).unwrap();
        let locked_video_path = locked_info.join("vault_clip.mp4");
        std::fs::copy(&video_path, &locked_video_path).unwrap();

        let state = DaemonState::open(&data_dir.join("suzaku.db"))
            .expect("state")
            .with_data_dir(data_dir.clone());

        let secret_phc = hash_test_password("open-sesame");
        {
            let mut db = state.db.lock().unwrap();
            db.conn()
                .execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [adopted_lib.to_string_lossy().as_ref()],
                )
                .unwrap();
            db.upsert_folders_batch(&[
                make_folder(1, "PUB001", "Renders", None),
                make_folder(2, "SEC002", "Private", Some(&secret_phc)),
            ])
            .unwrap();
            let tag_id: TagId = db
                .upsert_tag(&Tag {
                    id: TagId(1),
                    name: "cinematic".into(),
                    group_id: None,
                    parent_id: None,
                })
                .unwrap();
            let mut public_video = make_item(
                1,
                "VIDPUBLIC0001",
                "hero_clip",
                "mp4",
                MediaKind::Video,
                Some(3_000),
            );
            public_video.folders = vec![FolderId(1)];
            public_video.tags = vec![TagAssignment {
                tag_id,
                suggested: false,
                provenance: Provenance {
                    source: "user".into(),
                    updated_at_ms: 1_700_000_000_000,
                    confidence_bps: None,
                },
            }];
            public_video.url = Some("https://example.com/reel".into());
            public_video.content_rating = ContentRating::Suggestive;
            let mut secret_video = make_item(
                2,
                "VIDSECRET0002",
                "vault_clip",
                "mp4",
                MediaKind::Video,
                Some(3_000),
            );
            secret_video.folders = vec![FolderId(2)];
            db.upsert_items_batch(&[public_video, secret_video])
                .unwrap();
        }
        state.hydrate_index().unwrap();

        let primary = "desktop-primary-tok";
        let mobile = "mobile-paired-tok";
        let addr = spawn_router(build_router_with_options(
            state.clone(),
            RouterOptions {
                bearer_token: Some(primary.into()),
                extra_bearer_tokens: vec![mobile.into()],
                allow_non_loopback_host: true,
                ..Default::default()
            },
        ))
        .await;

        // --- A. scrubPreview on public video ---
        let (st, hdrs1, bytes1) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=VIDPUBLIC0001&atMs=250",
            Some(mobile),
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            hdrs1.get("content-type").and_then(|v| v.to_str().ok()),
            Some("image/jpeg")
        );
        assert_eq!(
            hdrs1.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("private, max-age=3600")
        );
        assert!(bytes1.starts_with(&[0xFF, 0xD8, 0xFF]));
        let etag1 = hdrs1
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .expect("etag")
            .to_string();

        // Nearby timestamp in the same 1s bucket (400 ms -> 0 ms) hits cache & matches ETag.
        let (st, hdrs2, bytes2) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=VIDPUBLIC0001&atMs=400",
            Some(mobile),
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(bytes2, bytes1);
        assert_eq!(
            hdrs2.get("etag").and_then(|v| v.to_str().ok()),
            Some(etag1.as_str())
        );

        // Conditional If-None-Match -> 304 Not Modified.
        let (st, _, body_304) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=VIDPUBLIC0001&atMs=300",
            Some(mobile),
            None,
            &[("if-none-match", &etag1)],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_MODIFIED);
        assert!(body_304.is_empty());

        // --- B. scrubPreview on unlocked protected video returns Cache-Control: no-store ---
        let (st, _, _) = send(
            addr,
            "POST",
            "/api/folder/unlock",
            Some(mobile),
            Some(json!({"id": "SEC002", "password": "open-sesame"})),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let cache_len_before = state.scrub_preview_cache.lock().unwrap().len();
        let (st, hdrs_sec, bytes_sec) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=VIDSECRET0002&atMs=1000",
            Some(mobile),
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            hdrs_sec.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(bytes_sec.starts_with(&[0xFF, 0xD8, 0xFF]));
        // Protected frames must never be retained in the shared in-memory scrub cache.
        assert_eq!(
            state.scrub_preview_cache.lock().unwrap().len(),
            cache_len_before
        );
        // Verify no scrub cache files were written to disk in the item's directory.
        let files_in_locked: Vec<String> = std::fs::read_dir(&locked_info)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(files_in_locked, vec!["vault_clip.mp4".to_string()]);

        // Re-locking SEC002 immediately blocks the mobile session again (uniform 404).
        let (st, _, _) = send(
            addr,
            "POST",
            "/api/folder/lock",
            Some(mobile),
            Some(json!({"id": "SEC002"})),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _, _) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=VIDSECRET0002&atMs=1000",
            Some(mobile),
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Another token (desktop primary) that has NOT unlocked SEC002 still gets uniform 404!
        let (st, _, _) = send(
            addr,
            "GET",
            "/api/item/scrubPreview?id=VIDSECRET0002&atMs=1000",
            Some(primary),
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // --- C. captureFrame mode="thumbnail" writes custom poster without touching adopted lib ---
        let (st, _, body_thumb) = send(
            addr,
            "POST",
            "/api/item/captureFrame",
            Some(mobile),
            Some(json!({
                "id": "VIDPUBLIC0001",
                "positionMs": 1200,
                "mode": "thumbnail"
            })),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let thumb_json: Value = serde_json::from_slice(&body_thumb).unwrap();
        assert_eq!(thumb_json["status"], "success");
        assert_eq!(thumb_json["data"]["mode"], "thumbnail");
        assert_eq!(thumb_json["data"]["thumbnailRewritten"], true);
        let written_thumb = PathBuf::from(
            thumb_json["data"]["thumbnailPath"]
                .as_str()
                .expect("thumbnailPath"),
        );
        assert!(written_thumb.is_file());
        assert!(
            written_thumb.starts_with(data_dir.join("uploads").canonicalize().unwrap()),
            "custom thumbnail must be written in Suzaku uploads, not adopted library"
        );
        // Adopted library directory still only has the original video.
        let adopted_files: Vec<String> = std::fs::read_dir(&adopted_info)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(adopted_files, vec!["hero_clip.mp4".to_string()]);

        // --- D. captureFrame mode="newItem" creates inherited PNG item ---
        let (st, _, body_new) = send(
            addr,
            "POST",
            "/api/item/captureFrame",
            Some(mobile),
            Some(json!({
                "id": "VIDPUBLIC0001",
                "positionMs": 2000,
                "mode": "newItem"
            })),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let new_json: Value = serde_json::from_slice(&body_new).unwrap();
        assert_eq!(new_json["status"], "success");
        let data = &new_json["data"];
        assert_eq!(data["mode"], "newItem");
        assert_eq!(data["sourceId"], "VIDPUBLIC0001");
        assert_eq!(data["name"], "hero_clip_00-02");
        assert_eq!(data["ext"], "png");
        assert_eq!(data["width"], 160);
        assert_eq!(data["height"], 120);
        assert_eq!(data["url"], "https://example.com/reel");
        assert_eq!(data["folders"], json!(["PUB001"]));
        assert_eq!(data["tags"], json!(["cinematic"]));

        let new_id = data["id"].as_str().expect("new item id");
        // Verify captured newItem inherited source item's content_rating.
        {
            let db = state.db.lock().unwrap();
            let rating: String = db
                .conn()
                .query_row(
                    "SELECT content_rating FROM items WHERE eagle_id = ?1",
                    [new_id],
                    |row| row.get(0),
                )
                .expect("captured item row");
            assert_eq!(rating, ContentRating::Suggestive.as_str());
        }
        let stored_png = data_dir
            .join("uploads")
            .join(format!("{new_id}.info"))
            .join("hero_clip_00-02.png");
        let png_bytes = std::fs::read(&stored_png).expect("stored png exists");
        assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));

        // --- E. captureFrame releases its ffmpeg permit BEFORE waiting on SQLite writer lock ---
        // Hold the writer mutex before issuing captureFrame (prep uses the read-only pool on a
        // file-backed DB, then ffmpeg runs and drops its permit, then persist blocks on lock_db).
        let entries_before = std::fs::read_dir(data_dir.join("uploads"))
            .unwrap()
            .filter_map(Result::ok)
            .count();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let hold_state = state.clone();
        let holder = std::thread::spawn(move || {
            let _guard = hold_state.db.lock().expect("hold writer lock");
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().expect("writer lock acquired");
        let req_task = tokio::spawn(send(
            addr,
            "POST",
            "/api/item/captureFrame",
            Some(mobile),
            Some(json!({
                "id": "VIDPUBLIC0001",
                "positionMs": 1500,
                "mode": "newItem"
            })),
            &[],
        ));
        // Wait until captureFrame has completed ffmpeg and released its permit while blocked on DB.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut saw_permit_free_while_blocked = false;
        while tokio::time::Instant::now() < deadline {
            if !req_task.is_finished()
                && state.ffmpeg_frame.available_permits() == crate::state::FFMPEG_FRAME_PERMITS
            {
                // Confirm the new upload directory was already created after ffmpeg exited while
                // the writer lock is still held.
                let upload_entries = std::fs::read_dir(data_dir.join("uploads"))
                    .unwrap()
                    .filter_map(Result::ok)
                    .count();
                if upload_entries > entries_before {
                    saw_permit_free_while_blocked = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = release_tx.send(());
        holder.join().expect("holder thread joined");
        assert!(
            saw_permit_free_while_blocked,
            "captureFrame must release its ffmpeg_frame permit before writing to SQLite"
        );
        let (st, _, _) = req_task.await.expect("captureFrame task joined");
        assert_eq!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn scrub_preview_coalesced_deduplicates_concurrent_requests_on_one_ffmpeg_permit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let state = DaemonState::open_in_memory().expect("open state");
        let executions = Arc::new(AtomicUsize::new(0));
        let in_extract = Arc::new(tokio::sync::Notify::new());
        let release_extract = Arc::new(std::sync::Barrier::new(2));

        // Hold 1 of the 2 ffmpeg permits so only 1 permit remains; 6 concurrent requests for the
        // same key must coalesce onto 1 leader execution without starving or failing.
        let _held_permit = state
            .ffmpeg_frame
            .clone()
            .acquire_owned()
            .await
            .expect("hold 1 permit");
        assert_eq!(state.ffmpeg_frame.available_permits(), 1);

        let mut tasks = Vec::new();
        for _ in 0..6 {
            let st = state.clone();
            let execs = Arc::clone(&executions);
            let started = Arc::clone(&in_extract);
            let gate = Arc::clone(&release_extract);
            tasks.push(tokio::spawn(async move {
                scrub_preview_coalesced(&st, "1|/v.mp4|etag|1000|320".to_string(), move || {
                    execs.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    gate.wait();
                    Ok(vec![0xFF, 0xD8, 0xFF, 0xD9])
                })
                .await
            }));
        }

        // Wait until the single leader enters the extractor, let all 5 followers attach, verify
        // only 1 in-flight slot is active, then release the leader.
        in_extract.notified().await;
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(state.scrub_preview_flight.in_flight_count(), 1);
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        release_extract.wait();

        let mut results = Vec::new();
        for task in tasks {
            let bytes = task.await.expect("join").expect("coalesced scrub succeeds");
            results.push(bytes);
        }
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert_eq!(state.scrub_preview_flight.in_flight_count(), 0);
        assert_eq!(state.ffmpeg_frame.available_permits(), 1);
        for bytes in &results {
            assert_eq!(bytes.as_ref(), &[0xFF, 0xD8, 0xFF, 0xD9]);
            assert!(Arc::ptr_eq(bytes, &results[0]));
        }
    }
}
