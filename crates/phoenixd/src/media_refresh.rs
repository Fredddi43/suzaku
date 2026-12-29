//! `POST /api/item/refreshPalette`, `POST /api/item/refreshThumbnail` `{id}` (Eagle),
//! `POST /api/item/setThumbnail` `{id, dataBase64 | path}`, and
//! `POST /api/item/resetThumbnail` `{id}`.
//!
//! `refreshPalette` / `refreshThumbnail` read the item's original again with the same probe an
//! upload runs ([`phoenix_media::ingest`]) and store the new colour palette, upright dimensions
//! and perceptual hash in Phoenix's database. `refreshThumbnail` also rewrites the thumbnail
//! file, but only for an item whose files Suzaku owns (`<data_dir>/uploads/<id>.info`).
//!
//! `setThumbnail` sets a custom thumbnail for *any* item (including non-previewable files and
//! adopted Eagle items) by writing the new thumbnail into Suzaku's own
//! `<data_dir>/uploads/<id>.info/` directory (never modifying an adopted Eagle library) and
//! updating the item's palette, perceptual hash, and `modified_at_ms`.
//!
//! `resetThumbnail` removes any custom thumbnail override under `<data_dir>/uploads/<id>.info/`
//! (never touching adopted Eagle libraries or original files) and regenerates the default
//! thumbnail/video poster, perceptual hash, and palette from the original media.

use std::path::{Path, PathBuf};

use axum::{Extension, Json, extract::State, http::StatusCode, response::Response};
use base64::Engine as _;
use phoenix_core::MediaKind;
use phoenix_db::items::ItemRepository;
use phoenix_media::custom_thumb::{
    CustomThumbError, CustomThumbTarget, has_uploads_thumbnail_sidecar, remove_custom_thumbnails,
    write_custom_thumb,
};
use phoenix_media::ingest::{
    MediaProbe, decode_oriented_bytes, decode_oriented_file, probe_image, probe_image_file,
    probe_video,
};
use serde_json::{Value, json};

use crate::api::{
    ApiError, Caller, begin_item_update, current_session_id, ensure_item_unlocked,
    find_thumbnail_file, item_id_from_json, lock_db, lock_db_writable, lookup_media, now_ms,
    require_writable, run_json, sql_err, storage, upload_root_with_library,
};
use crate::state::DaemonState;

const FORBID_SET_THUMBNAIL: &str = "setting custom thumbnails is only available from this computer";
/// Maximum decoded image bytes accepted by `POST /api/item/setThumbnail` (32 MiB).
const MAX_CUSTOM_THUMB_BYTES: usize = 32 * 1024 * 1024;

fn custom_thumb_err(err: CustomThumbError) -> ApiError {
    match err {
        CustomThumbError::Forbidden(msg) => ApiError::forbidden(msg),
        CustomThumbError::Unreachable(msg) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, msg),
        CustomThumbError::Io(msg) => ApiError::internal(msg),
    }
}

/// Probes the original at `path` (images, SVG/SVGZ, HEIF/AVIF, fonts, and videos); `None` for
/// anything else.
fn probe_original(path: &Path, kind: MediaKind) -> Option<MediaProbe> {
    if phoenix_media::font::is_font_path(path) {
        return phoenix_media::ingest::probe_font_file(path);
    }
    if phoenix_media::model3d::is_model3d_path(path) {
        return phoenix_media::ingest::probe_model3d_file(path);
    }
    match kind {
        MediaKind::Video => probe_video(&phoenix_media::video::FfmpegVideoPipeline::new(), path),
        _ => probe_image_file(path),
    }
}

/// Replaces the `{stem}_thumbnail.*` sidecar next to `original` with `thumb`: written to a
/// temporary name first, then renamed over, so a reader never sees half a file.
fn write_thumbnail(original: &Path, thumb: &phoenix_media::ingest::Thumb) -> Result<(), ApiError> {
    let dir = original
        .parent()
        .ok_or_else(|| ApiError::internal("original has no directory"))?;
    let stem = original
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| ApiError::internal("original has no file name"))?;
    let target = dir.join(format!("{stem}_thumbnail.{}", thumb.ext));
    let staging = dir.join(format!(".{stem}_thumbnail.refresh"));
    std::fs::write(&staging, &thumb.bytes)
        .map_err(|error| ApiError::internal(format!("write thumbnail: {error}")))?;
    if let Err(error) = std::fs::rename(&staging, &target) {
        let _ = std::fs::remove_file(&staging);
        return Err(ApiError::internal(format!("replace thumbnail: {error}")));
    }
    // A thumbnail of another type (a JPEG that is now a lossless WebP) would shadow the new one.
    for ext in ["png", "webp", "jpg", "jpeg", "gif", "avif"] {
        if ext != thumb.ext {
            let stale = dir.join(format!("{stem}_thumbnail.{ext}"));
            if stale.is_file() {
                let _ = std::fs::remove_file(stale);
            }
        }
    }
    Ok(())
}

/// Whether `path` lies in Suzaku's own `<data_dir>/uploads` (never an Eagle library file).
fn in_uploads(state: &DaemonState, path: &Path) -> bool {
    let Some(uploads) = state
        .uploads_parent()
        .map(|data_dir| data_dir.join("uploads"))
        .and_then(|uploads| uploads.canonicalize().ok())
    else {
        return false;
    };
    path.starts_with(&uploads)
}

/// Refreshes the palette (and, with `thumbnail`, Suzaku's own thumbnail file) of item `raw`.
pub(crate) fn refresh(state: &DaemonState, raw: &str, thumbnail: bool) -> Result<Value, ApiError> {
    require_writable(state)?;
    let (media, _dirs) = lookup_media(state, raw)?;
    let original: PathBuf = crate::original::source_path(state, raw)?;
    // Decoding runs before the writer is taken.
    let probe = probe_original(&original, media.kind).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the original could not be decoded as an image or video",
        )
    })?;
    let refreshed_exif =
        if media.kind == MediaKind::Image && phoenix_db::exif::is_exif_capable_ext(&media.ext) {
            crate::api::probe_exif_row_for_file(media.id, &original, now_ms())
        } else {
            None
        };
    let owned = in_uploads(state, &original);
    let thumbnail_rewritten = match (&probe.thumb, thumbnail && owned) {
        (Some(thumb), true) => {
            write_thumbnail(&original, thumb)?;
            true
        }
        _ => false,
    };

    let db = lock_db_writable(state)?;
    let tx = begin_item_update(&db)?;
    let mut item = db
        .get_item(media.id)
        .map_err(storage)?
        .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
    item.palettes = probe.palettes;
    if probe.width > 0 && probe.height > 0 {
        item.width = probe.width;
        item.height = probe.height;
    }
    if probe.phash.is_some() {
        item.phash = probe.phash;
    }
    item.modified_at_ms = now_ms();
    phoenix_db::items::upsert_item_in_tx(&tx, &item).map_err(storage)?;
    if let Some(exif_row) = refreshed_exif {
        phoenix_db::exif::upsert_item_exif(&tx, &exif_row).map_err(storage)?;
    }
    // The original file may have been edited or replaced on disk: drop any cached OCR text so
    // background OCR re-indexes the updated image.
    phoenix_db::ocr::delete_item_ocr(&tx, media.id).map_err(storage)?;
    tx.commit().map_err(sql_err("commit palette refresh"))?;
    state.index_item_rewritten(&db, &item, None, None);
    drop(db);
    let palettes: Vec<String> = item
        .palettes
        .iter()
        .map(|swatch| format!("#{:02x}{:02x}{:02x}", swatch.r, swatch.g, swatch.b))
        .collect();
    Ok(json!({
        "id": item.eagle_id.0,
        "palettes": palettes,
        "width": item.width,
        "height": item.height,
        "thumbnailRewritten": thumbnail_rewritten,
    }))
}

fn body_id(body: &Value) -> Result<String, ApiError> {
    item_id_from_json(body).ok_or_else(|| ApiError::bad_request("missing item id"))
}

/// `POST /api/item/refreshPalette` `{id}` (Eagle).
pub async fn refresh_palette(
    State(state): State<DaemonState>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || refresh(&state, &body_id(&body)?, false)).await
}

/// `POST /api/item/refreshThumbnail` `{id}` (Eagle).
pub async fn refresh_thumbnail(
    State(state): State<DaemonState>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || refresh(&state, &body_id(&body)?, true)).await
}

/// Decodes a custom thumbnail image from either `dataBase64` (`imageBase64`/`data`) or a local
/// `path` (`filePath`) field in `body`.
fn decode_custom_thumbnail_input(body: &Value) -> Result<image::DynamicImage, ApiError> {
    if let Some(raw_b64) = body
        .get("dataBase64")
        .or_else(|| body.get("imageBase64"))
        .or_else(|| body.get("data"))
        .and_then(Value::as_str)
    {
        let payload = raw_b64
            .trim()
            .split_once(";base64,")
            .map_or(raw_b64.trim(), |(_, rest)| rest);
        if payload.is_empty() {
            return Err(ApiError::bad_request("dataBase64 is empty"));
        }
        // Reject oversized base64 payloads before decoding (~4/3 expansion).
        if payload.len() > MAX_CUSTOM_THUMB_BYTES / 3 * 4 + 16 {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "custom thumbnail exceeds the 32 MiB limit",
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|err| ApiError::bad_request(format!("invalid base64 image: {err}")))?;
        if bytes.len() > MAX_CUSTOM_THUMB_BYTES {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "custom thumbnail exceeds the 32 MiB limit",
            ));
        }
        return decode_oriented_bytes(&bytes).ok_or_else(|| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "could not decode custom thumbnail image",
            )
        });
    }

    if let Some(path_str) = body
        .get("path")
        .or_else(|| body.get("filePath"))
        .and_then(Value::as_str)
    {
        let path = Path::new(path_str.trim());
        if path_str.trim().is_empty() {
            return Err(ApiError::bad_request("path is empty"));
        }
        let meta = std::fs::metadata(path).map_err(|_| {
            ApiError::not_found(format!(
                "thumbnail source file not found: {}",
                path.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(ApiError::bad_request("path must be a regular file"));
        }
        if meta.len() > MAX_CUSTOM_THUMB_BYTES as u64 {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "custom thumbnail exceeds the 32 MiB limit",
            ));
        }
        return decode_oriented_file(path).ok_or_else(|| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "could not decode custom thumbnail image",
            )
        });
    }

    Err(ApiError::bad_request(
        "provide either `dataBase64` or `path` for the custom thumbnail",
    ))
}

/// Applies an already-decoded custom thumbnail image to item `raw`, writing into Suzaku's own
/// `uploads/<eagle_id>.info/` directory via [`phoenix_media::custom_thumb`] (preserving adopted
/// originals and never overwriting `*_thumbnail.*` originals) and updating palette, pHash, and
/// `modified_at_ms`.
pub(crate) fn apply_custom_thumbnail_image(
    state: &DaemonState,
    raw: &str,
    decoded: &image::DynamicImage,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    // Enforces item existence (404) and locked-folder access (403).
    let (media, _dirs) = lookup_media(state, raw)?;
    // Validates `uploads_allowed` (never inside an adopted Eagle library) and symlink safety.
    let (data_dir, library_root) = upload_root_with_library(state)?;
    // Probe before taking the SQLite writer lock.
    let probe = probe_image(decoded);
    let thumb = probe
        .thumb
        .as_ref()
        .ok_or_else(|| ApiError::internal("failed to encode custom thumbnail"))?;
    let target = CustomThumbTarget {
        data_dir: &data_dir,
        library_root: library_root.as_deref(),
        require_existing_data_dir: false,
        eagle_id: &media.eagle_id,
        item_name: &media.name,
        item_ext: &media.ext,
    };

    // Perform the fast atomic disk write inside `lock_db` right after re-verifying Read-Only Mode
    // and locked-folder access so a concurrent toggle/lock can never leave disk mutated while
    // returning 423/403.
    let session_id = current_session_id();
    let db = lock_db(state)?;
    require_writable(state)?;
    ensure_item_unlocked(state, &db, session_id, media.id)?;
    let written = write_custom_thumb(&target, thumb).map_err(custom_thumb_err)?;
    let tx = begin_item_update(&db)?;
    let mut item = db
        .get_item(media.id)
        .map_err(storage)?
        .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
    item.palettes = probe.palettes;
    if probe.phash.is_some() {
        item.phash = probe.phash;
    }
    item.modified_at_ms = phoenix_db::items::next_item_stamp(&tx, now_ms()).map_err(storage)?;
    phoenix_db::items::upsert_item_in_tx(&tx, &item).map_err(storage)?;
    tx.commit().map_err(sql_err("commit custom thumbnail"))?;
    state.index_item_rewritten(&db, &item, None, None);
    drop(db);

    let palettes: Vec<String> = item
        .palettes
        .iter()
        .map(|swatch| format!("#{:02x}{:02x}{:02x}", swatch.r, swatch.g, swatch.b))
        .collect();
    Ok(json!({
        "id": item.eagle_id.0,
        "palettes": palettes,
        "width": item.width,
        "height": item.height,
        "thumbnailRewritten": true,
        "thumbnailPath": written.to_string_lossy(),
        "modifiedAtMs": item.modified_at_ms,
    }))
}

/// Sets a custom thumbnail for item `raw` from `body` (`dataBase64` or `path`), writing into
/// Suzaku's own `uploads/<eagle_id>.info/` directory and updating palette, pHash, and `modified_at_ms`.
pub(crate) fn set_custom_thumbnail(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    require_writable(state)?;
    let raw = body_id(body)?;
    // Enforces item existence (404) and locked-folder access (403) before decoding input.
    let _ = lookup_media(state, &raw)?;
    let _ = upload_root_with_library(state)?;
    let decoded = decode_custom_thumbnail_input(body)?;
    apply_custom_thumbnail_image(state, &raw, &decoded)
}

/// Resets any custom thumbnail override for item `raw`, removing custom sidecars under
/// `<data_dir>/uploads/<eagle_id>.info/` (never touching adopted Eagle libraries or original
/// files), regenerating the default thumbnail/video poster for Suzaku-owned media, and restoring
/// the original perceptual hash, palette, and `modified_at_ms`.
pub(crate) fn reset_custom_thumbnail(
    state: &DaemonState,
    body: &Value,
    trusted: bool,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let raw = body_id(body)?;
    // Enforces item existence (404) and locked-folder access (403).
    let (media, dirs) = lookup_media(state, &raw)?;
    let (data_dir, library_root) = upload_root_with_library(state)?;

    let original = crate::original::source_path(state, &raw).ok();
    let owned = original.as_deref().is_some_and(|p| in_uploads(state, p));
    // Probe the original before taking `lock_db` or modifying anything on disk.
    let mut probe = original
        .as_deref()
        .and_then(|orig| probe_original(orig, media.kind));
    if owned
        && matches!(
            media.kind,
            MediaKind::Video | MediaKind::Image | MediaKind::AnimatedImage
        )
        && probe.as_ref().and_then(|p| p.thumb.as_ref()).is_none()
    {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            if media.kind == MediaKind::Video {
                "could not regenerate default video cover from original"
            } else {
                "could not regenerate default thumbnail from original"
            },
        ));
    }

    // For an adopted Eagle item whose original could not be probed directly (e.g. a video without
    // ffmpeg), probe Eagle's own non-uploads sidecar thumbnail BEFORE taking `lock_db`.
    let eagle_fallback_thumb = (!owned).then(|| {
        dirs.iter()
            .filter(|dir| dir.is_dir() && !in_uploads(state, dir))
            .find_map(|dir| find_thumbnail_file(dir, &media).ok())
    });
    if probe.is_none()
        && let Some(Some(ref thumb_path)) = eagle_fallback_thumb
        && let Some(mut thumb_probe) = probe_image_file(thumb_path)
    {
        if media.kind == MediaKind::Video {
            thumb_probe.phash = None;
        }
        thumb_probe.width = 0;
        thumb_probe.height = 0;
        probe = Some(thumb_probe);
    }

    let target = CustomThumbTarget {
        data_dir: &data_dir,
        library_root: library_root.as_deref(),
        require_existing_data_dir: false,
        eagle_id: &media.eagle_id,
        item_name: &media.name,
        item_ext: &media.ext,
    };

    // Perform the fast disk write/removal inside `lock_db` right after re-verifying Read-Only
    // Mode and locked-folder access so a concurrent toggle/lock never mutates disk on 423/403.
    let session_id = current_session_id();
    let db = lock_db(state)?;
    require_writable(state)?;
    ensure_item_unlocked(state, &db, session_id, media.id)?;

    let (custom_removed, regenerated_path) = if owned {
        if let Some(thumb) = probe.as_ref().and_then(|p| p.thumb.as_ref()) {
            let had_sidecar = has_uploads_thumbnail_sidecar(&target).map_err(custom_thumb_err)?;
            let written = write_custom_thumb(&target, thumb).map_err(custom_thumb_err)?;
            (had_sidecar, Some(written))
        } else {
            let report = remove_custom_thumbnails(&target).map_err(custom_thumb_err)?;
            (!report.removed_paths.is_empty(), None)
        }
    } else {
        let report = remove_custom_thumbnails(&target).map_err(custom_thumb_err)?;
        (!report.removed_paths.is_empty(), None)
    };

    // Resolve the effective thumbnail path after reset across remaining item directories.
    let resolved_thumb = regenerated_path.clone().or_else(|| {
        dirs.iter()
            .filter(|dir| dir.is_dir())
            .find_map(|dir| find_thumbnail_file(dir, &media).ok())
    });

    let (new_palettes, new_phash, new_width, new_height) = match probe {
        Some(p) => (p.palettes, p.phash, p.width, p.height),
        None => (Vec::new(), None, 0, 0),
    };

    let tx = begin_item_update(&db)?;
    let mut item = db
        .get_item(media.id)
        .map_err(storage)?
        .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
    item.palettes = new_palettes;
    item.phash = new_phash;
    if new_width > 0 && new_height > 0 {
        item.width = new_width;
        item.height = new_height;
    }
    item.modified_at_ms = phoenix_db::items::next_item_stamp(&tx, now_ms()).map_err(storage)?;
    phoenix_db::items::upsert_item_in_tx(&tx, &item).map_err(storage)?;
    tx.commit().map_err(sql_err("commit thumbnail reset"))?;
    state.index_item_rewritten(&db, &item, None, None);
    drop(db);

    let palettes: Vec<String> = item
        .palettes
        .iter()
        .map(|swatch| format!("#{:02x}{:02x}{:02x}", swatch.r, swatch.g, swatch.b))
        .collect();
    let mut reply = json!({
        "id": item.eagle_id.0,
        "palettes": palettes,
        "width": item.width,
        "height": item.height,
        "customThumbnailRemoved": custom_removed,
        "thumbnailRegenerated": regenerated_path.is_some(),
        "modifiedAtMs": item.modified_at_ms,
    });
    if trusted {
        reply["thumbnailPath"] = json!(
            resolved_thumb
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
        );
    }
    Ok(reply)
}

/// `POST /api/item/setThumbnail` `{id, dataBase64 | path}` (trusted local caller).
pub async fn set_thumbnail(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        caller.require_trusted(FORBID_SET_THUMBNAIL)?;
        set_custom_thumbnail(&state, &body)
    })
    .await
}

/// `POST /api/item/resetThumbnail` `{id}` (desktop or paired mobile caller).
pub async fn reset_thumbnail(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || reset_custom_thumbnail(&state, &body, caller.trusted)).await
}
