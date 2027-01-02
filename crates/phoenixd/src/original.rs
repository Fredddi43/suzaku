//! `GET /api/item/original?id=` — the full-resolution original with HTTP `Range` streaming, so a
//! phone can scrub through large videos without the daemon loading them into memory.
//!
//! The file is read-only: it is looked up in `<data_dir>/uploads/<eagle_id>.info/` first and then
//! in the adopted library's `images/<eagle_id>.info/`.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::time::UNIX_EPOCH;

use axum::{
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use phoenix_db::items::ItemMedia;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::api::{ApiError, is_plain_file_name};
use crate::state::DaemonState;

/// Bytes read per stream chunk.
const CHUNK: usize = 64 * 1024;

/// A parsed `Range` request against a file of known length.
#[derive(Debug, PartialEq, Eq)]
pub enum RangeSpec {
    /// No `Range` header (or one that must be ignored): send the whole file.
    Full,
    /// Inclusive byte range, already clamped to the file.
    Partial { start: u64, end: u64 },
    /// Unsatisfiable or malformed: `416`.
    Unsatisfiable,
}

/// Parses a single `bytes=` range: `start-end`, `start-` or `-suffix`.
///
/// A header without `=`, a different unit or several comma-separated ranges are ignored (full
/// response). Anything else that is malformed or lies outside the file is unsatisfiable.
pub fn parse_range(value: &str, len: u64) -> RangeSpec {
    let value = value.trim();
    // RFC 9110 §14.2: a Range header that is not a valid `unit=spec` is ignored.
    let Some((unit, spec)) = value.split_once('=') else {
        return RangeSpec::Full;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return RangeSpec::Full;
    }
    let spec = spec.trim();
    if spec.contains(',') {
        return RangeSpec::Full;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return RangeSpec::Unsatisfiable;
    };
    let (first, last) = (first.trim(), last.trim());
    if len == 0 {
        return RangeSpec::Unsatisfiable;
    }
    if first.is_empty() {
        // Suffix range: the last N bytes.
        let Ok(suffix) = last.parse::<u64>() else {
            return RangeSpec::Unsatisfiable;
        };
        if suffix == 0 {
            return RangeSpec::Unsatisfiable;
        }
        return RangeSpec::Partial {
            start: len.saturating_sub(suffix),
            end: len - 1,
        };
    }
    let Ok(start) = first.parse::<u64>() else {
        return RangeSpec::Unsatisfiable;
    };
    if start >= len {
        return RangeSpec::Unsatisfiable;
    }
    let end = if last.is_empty() {
        len - 1
    } else {
        match last.parse::<u64>() {
            Ok(end) if end >= start => end.min(len - 1),
            _ => return RangeSpec::Unsatisfiable,
        }
    };
    RangeSpec::Partial { start, end }
}

/// Image/video/ftyp magic-byte sniffing. `None` when the bytes are not a known format.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if let Some(raw_kind) = phoenix_media::raw::sniff_unambiguous_raw_kind(bytes) {
        return Some(match raw_kind {
            phoenix_media::raw::RawKind::CanonCr2 => "image/x-canon-cr2",
            phoenix_media::raw::RawKind::CanonCr3 => "image/x-canon-cr3",
            phoenix_media::raw::RawKind::FujiRaf => "image/x-fuji-raf",
            phoenix_media::raw::RawKind::OlympusOrf => "image/x-olympus-orf",
            phoenix_media::raw::RawKind::PanasonicRw2 => "image/x-panasonic-rw2",
            phoenix_media::raw::RawKind::TiffRaw => "image/tiff",
        });
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"BM") && bytes.len() >= 14 {
        Some("image/bmp")
    } else if bytes.starts_with(&[b'I', b'I', 0x2A, 0x00])
        || bytes.starts_with(&[b'M', b'M', 0x00, 0x2A])
    {
        Some("image/tiff")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        match phoenix_media::heif::sniff_heif_kind(bytes) {
            Some(phoenix_media::heif::HeifKind::Avif) => Some("image/avif"),
            Some(phoenix_media::heif::HeifKind::Heic) => Some("image/heic"),
            _ => None,
        }
    } else {
        None
    }
}

fn sniff_container(bytes: &[u8]) -> Option<&'static str> {
    if let Some(mime) = sniff_image_mime(bytes) {
        return Some(mime);
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        // HEIF family brands are ambiguous (HEIC or AVIF): leave them to the extension.
        if matches!(&bytes[8..12], b"mif1" | b"msf1") {
            return None;
        }
        return Some(if &bytes[8..10] == b"qt" {
            "video/quicktime"
        } else if &bytes[8..12] == b"M4A " {
            "audio/mp4"
        } else {
            "video/mp4"
        });
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("video/webm");
    }
    if bytes.starts_with(b"%PDF") {
        return Some("application/pdf");
    }
    if bytes.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if bytes.starts_with(b"fLaC") {
        return Some("audio/flac");
    }
    None
}

/// MIME type for a file path's extension, see [`mime_for_ext`].
pub fn mime_for_path(path: &FsPath) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    mime_for_ext(&extension)
}

/// Extensions a browser would execute or render as an active document (script, markup, style).
/// They are never served under their real type: see [`harden`].
const ACTIVE_EXTENSIONS: [&str; 10] = [
    "svg", "svgz", "html", "htm", "xhtml", "js", "mjs", "cjs", "css", "xml",
];

/// True for scriptable web formats that must only ever be downloaded, never rendered.
pub fn is_active_ext(extension: &str) -> bool {
    ACTIVE_EXTENSIONS
        .iter()
        .any(|active| extension.eq_ignore_ascii_case(active))
}

/// True when the file's extension is an active web format.
pub fn is_active_path(path: &FsPath) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(is_active_ext)
}

/// `Content-Security-Policy` sent on every file response.
const FILE_CSP: &str = "sandbox; default-src 'none'";

/// Adds the headers that keep a served user file inert: no MIME sniffing, a sandboxing CSP and,
/// for active web formats, a forced download.
pub fn harden(headers: &mut HeaderMap, active: bool) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(FILE_CSP),
    );
    if active {
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
}

/// MIME type for a file extension. Active web formats (see [`is_active_ext`]) and unknown
/// extensions map to `application/octet-stream`.
pub fn mime_for_ext(extension: &str) -> &'static str {
    match extension {
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "heic" | "heif" => "image/heic",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "ico" => "image/x-icon",
        "psd" => "image/vnd.adobe.photoshop",
        "dng" => "image/x-adobe-dng",
        "cr2" => "image/x-canon-cr2",
        "cr3" => "image/x-canon-cr3",
        "nef" => "image/x-nikon-nef",
        "arw" => "image/x-sony-arw",
        "orf" => "image/x-olympus-orf",
        "rw2" => "image/x-panasonic-rw2",
        "pef" => "image/x-pentax-pef",
        "raf" => "image/x-fuji-raf",
        "srw" => "image/x-samsung-srw",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wma" => "audio/x-ms-wma",
        "pdf" => "application/pdf",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttc" => "font/collection",
        "glb" => "model/gltf-binary",
        "gltf" => "model/gltf+json",
        "obj" => "model/obj",
        "stl" => "model/stl",
        "json" => "application/json; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn is_thumbnail_name(name: &str) -> bool {
    name.rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .ends_with("_thumbnail")
}

/// Finds the original file inside an item directory without trusting any path from the item.
///
/// The common case, a file named exactly `<name>.<ext>`, costs one `stat`; the directory is
/// only listed when that file is missing.
pub(crate) fn find_original(info_dir: &FsPath, item: &ItemMedia) -> Option<PathBuf> {
    let wanted = if item.ext.is_empty() {
        item.name.clone()
    } else {
        format!("{}.{}", item.name, item.ext)
    };
    if is_plain_file_name(&wanted) {
        let direct = info_dir.join(&wanted);
        if direct.is_file() {
            return Some(direct);
        }
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(info_dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    let name_of = |path: &PathBuf| {
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string()
    };
    if let Some(exact) = files.iter().find(|path| name_of(path) == wanted) {
        return Some(exact.clone());
    }
    let expect_funscript = item.ext.eq_ignore_ascii_case("funscript");
    let candidates: Vec<&PathBuf> = files
        .iter()
        .filter(|path| {
            let name = name_of(path);
            let is_fs = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("funscript"));
            name != "metadata.json" && !is_thumbnail_name(&name) && (expect_funscript || !is_fs)
        })
        .collect();
    if let Some(by_ext) = candidates.iter().find(|path| {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(&item.ext))
    }) {
        return Some((*by_ext).clone());
    }
    (candidates.len() == 1).then(|| candidates[0].clone())
}

/// Body backing a served original: either a streamed disk file or a GPS-stripped in-memory copy.
enum OriginalBody {
    File(std::fs::File),
    Bytes(Vec<u8>),
}

/// An opened original: one file handle serves the validator, the sniff and the body.
struct OriginalFile {
    body: OriginalBody,
    len: u64,
    etag: String,
    /// `None` for a `304`, which carries no body and so needs no type.
    mime: Option<&'static str>,
    active: bool,
    /// `true` when the item belongs to any password-protected folder (even when unlocked for the
    /// calling session): emits `Cache-Control: no-store`.
    protected: bool,
}

pub(crate) fn source_path(state: &DaemonState, raw: &str) -> Result<PathBuf, ApiError> {
    locate(state, raw)
}

/// Resolves the canonical original path together with its item id and whether the item belongs to
/// any password-protected folder (even if the caller's session currently has it unlocked).
pub(crate) fn source_path_with_protection(
    state: &DaemonState,
    raw: &str,
) -> Result<(phoenix_core::ItemId, PathBuf, bool), ApiError> {
    let (item, dirs, protected) = crate::api::lookup_media_with_protection(state, raw)?;
    for info_dir in dirs {
        let Some(path) = find_original(&info_dir, &item) else {
            continue;
        };
        let path = path
            .canonicalize()
            .map_err(|_| ApiError::not_found("original file not found"))?;
        if !path.starts_with(&info_dir) {
            return Err(ApiError::forbidden("original escapes the item directory"));
        }
        return Ok((item.id, path, protected));
    }
    Err(ApiError::not_found("original file not found"))
}

/// The original's canonical path, checked to stay inside its item directory.
fn locate(state: &DaemonState, raw: &str) -> Result<PathBuf, ApiError> {
    source_path_with_protection(state, raw).map(|(_, path, _)| path)
}

/// Opens the original once. The content type is sniffed only when a body will be sent: a
/// revalidation that matches `If-None-Match` reads no bytes. When `remove_location` is true,
/// supported still image formats are rendered via `image_copy` with GPS EXIF stripped.
fn open_original(
    state: &DaemonState,
    raw: &str,
    headers: &HeaderMap,
    remove_location: bool,
    head_only: bool,
) -> Result<OriginalFile, ApiError> {
    let (item_id, path, protected) = source_path_with_protection(state, raw)?;
    if remove_location {
        return open_original_without_location(
            state, item_id, &path, protected, headers, head_only,
        );
    }
    let mut file = std::fs::File::open(&path)
        .map_err(|error| ApiError::internal(format!("open original: {error}")))?;
    let metadata = file
        .metadata()
        .map_err(|error| ApiError::internal(format!("stat original: {error}")))?;
    let etag = file_etag(&metadata);
    let not_modified = if_none_match_hits(headers, &etag);
    let mime = if not_modified {
        None
    } else {
        let mut head = [0u8; 32];
        let read = read_head(&mut file, &mut head)
            .map_err(|error| ApiError::internal(format!("read original: {error}")))?;
        // A sniffed container type wins, except that an explicit avif/heic extension beats an
        // ambiguous brand and TIFF-based camera RAW extensions beat generic `image/tiff`.
        let sniffed = sniff_container(&head[..read]);
        let mime = match sniffed {
            Some("image/tiff") if phoenix_media::raw::is_raw_path(&path) => mime_for_path(&path),
            Some(m) => m,
            None => mime_for_path(&path),
        };
        Some(mime)
    };
    Ok(OriginalFile {
        body: OriginalBody::File(file),
        len: metadata.len(),
        etag,
        mime,
        active: is_active_path(&path),
        protected,
    })
}

/// Returns `true` when `path` is an Animated PNG (contains an `acTL` chunk before the first
/// `IDAT` chunk). Re-encoding an APNG through `image_copy` would silently flatten it to 1 frame.
fn is_animated_png(path: &FsPath) -> Result<bool, ApiError> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)
        .map_err(|error| ApiError::internal(format!("open png: {error}")))?;
    let mut sig = [0u8; 8];
    if file.read_exact(&mut sig).is_err() || sig != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    {
        return Ok(false);
    }
    let mut header_buf = [0u8; 8];
    for _ in 0..4_096 {
        if file.read_exact(&mut header_buf).is_err() {
            return Ok(false);
        }
        let len = u32::from_be_bytes([header_buf[0], header_buf[1], header_buf[2], header_buf[3]]);
        let chunk_type = &header_buf[4..8];
        if chunk_type == b"acTL" {
            return Ok(true);
        }
        if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            return Ok(false);
        }
        let skip = i64::from(len) + 4; // payload + CRC32
        if file.seek(SeekFrom::Current(skip)).is_err() {
            return Ok(false);
        }
    }
    Ok(false)
}

fn open_original_without_location(
    state: &DaemonState,
    item_id: phoenix_core::ItemId,
    path: &FsPath,
    protected: bool,
    headers: &HeaderMap,
    head_only: bool,
) -> Result<OriginalFile, ApiError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let target_format = match ext.as_str() {
        "jpg" | "jpeg" | "jpe" => crate::image_copy::CopyFormat::Jpg,
        "png" => {
            if is_animated_png(path)? {
                return Err(ApiError::bad_request(
                    "removeLocation is not supported for animated PNG images",
                ));
            }
            crate::image_copy::CopyFormat::Png
        }
        "webp" => crate::image_copy::CopyFormat::Webp,
        "heic" | "heif" | "avif" => crate::image_copy::CopyFormat::Jpg,
        other if phoenix_media::raw::is_raw_ext(other) => crate::image_copy::CopyFormat::Jpg,
        _ => {
            return Err(ApiError::bad_request(
                "removeLocation is only supported for still JPEG, PNG, WebP, HEIF, AVIF and Camera RAW images",
            ));
        }
    };
    let metadata = std::fs::metadata(path)
        .map_err(|error| ApiError::internal(format!("stat original: {error}")))?;
    let base_etag = file_etag(&metadata);
    let etag = format!("{}-noloc\"", base_etag.trim_end_matches('"'));
    if if_none_match_hits(headers, &etag) {
        return Ok(OriginalFile {
            body: OriginalBody::Bytes(Vec::new()),
            len: 0,
            etag,
            mime: None,
            active: false,
            protected,
        });
    }
    if head_only {
        if protected {
            let db = crate::api::read_db(state)?;
            crate::api::ensure_item_unlocked(
                state,
                &db,
                crate::api::current_session_id(),
                item_id,
            )?;
        }
        let out_ext = match target_format {
            crate::image_copy::CopyFormat::Jpg => "jpg",
            crate::image_copy::CopyFormat::Png => "png",
            crate::image_copy::CopyFormat::Webp => "webp",
        };
        return Ok(OriginalFile {
            body: OriginalBody::Bytes(Vec::new()),
            len: 0,
            etag,
            mime: Some(mime_for_ext(out_ext)),
            active: false,
            protected,
        });
    }
    let _slot = state.image_render.try_acquire().map_err(|_| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Another image copy is rendering",
        )
    })?;
    let (out_ext, bytes) = crate::image_copy::render(
        path,
        &ext,
        phoenix_core::ItemEdit::default(),
        crate::image_copy::CopyOptions {
            format: Some(target_format),
            remove_location: true,
        },
    )?;
    // Re-verify folder lock after rendering so a concurrent re-lock never leaks vault bytes.
    if protected {
        let db = crate::api::read_db(state)?;
        crate::api::ensure_item_unlocked(state, &db, crate::api::current_session_id(), item_id)?;
    }
    let len = bytes.len() as u64;
    Ok(OriginalFile {
        body: OriginalBody::Bytes(bytes),
        len,
        etag,
        mime: Some(mime_for_ext(out_ext)),
        active: false,
        protected,
    })
}

/// Fills `head` as far as the file allows (a short `read` is not the end of the file).
fn read_head(file: &mut std::fs::File, head: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < head.len() {
        match std::io::Read::read(file, &mut head[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn if_none_match_hits(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .any(|value| etag_matches(value, etag))
}

/// Strong validator for a served file: modification time (ns) and length, as `"{mtime}-{len}"`.
pub(crate) fn file_etag(metadata: &std::fs::Metadata) -> String {
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    format!("\"{:x}-{:x}\"", mtime, metadata.len())
}

/// `If-None-Match` comparison (RFC 9110 §13.1.2): weak comparison, so a `W/` prefix is ignored,
/// any tag in a comma-separated list may match, and `*` matches any current file.
pub(crate) fn etag_matches(if_none_match: &HeaderValue, etag: &str) -> bool {
    let etag = etag.strip_prefix("W/").unwrap_or(etag);
    if_none_match.to_str().is_ok_and(|text| {
        text.split(',')
            .map(str::trim)
            .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
    })
}

fn empty(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

/// Streams `len` bytes starting at `start` from the already opened `file`, with bounded memory.
fn stream_range(file: std::fs::File, start: u64, len: u64) -> Body {
    struct Reader {
        file: tokio::fs::File,
        /// The handle was used to sniff the type, so it is positioned on the first read.
        positioned: bool,
        remaining: u64,
        start: u64,
    }
    let state = Reader {
        file: tokio::fs::File::from_std(file),
        positioned: false,
        remaining: len,
        start,
    };
    Body::from_stream(stream::unfold(state, |mut reader| async move {
        if reader.remaining == 0 {
            return None;
        }
        if !reader.positioned {
            if let Err(error) = reader
                .file
                .seek(std::io::SeekFrom::Start(reader.start))
                .await
            {
                reader.remaining = 0;
                return Some((Err(error), reader));
            }
            reader.positioned = true;
        }
        let want = usize::try_from(reader.remaining.min(CHUNK as u64)).unwrap_or(CHUNK);
        let mut buffer = vec![0u8; want];
        match reader.file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(read) => {
                buffer.truncate(read);
                reader.remaining -= read as u64;
                Some((Ok(bytes_from(buffer)), reader))
            }
            Err(error) => {
                reader.remaining = 0;
                Some((Err(error), reader))
            }
        }
    }))
}

fn bytes_from(buffer: Vec<u8>) -> axum::body::Bytes {
    axum::body::Bytes::from(buffer)
}

/// `GET` / `HEAD /api/item/original?id=[&removeLocation=1]`
pub async fn item_original(
    State(state): State<DaemonState>,
    method: Method,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(raw) = params.get("id").cloned() else {
        return ApiError::bad_request("missing id").into_response();
    };
    let remove_location = match params.get("removeLocation") {
        None => false,
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" => true,
            "0" | "false" => false,
            _ => {
                return ApiError::bad_request("removeLocation must be one of 1, 0, true, or false")
                    .into_response();
            }
        },
    };
    let head_only = method == Method::HEAD;
    let request_headers = headers.clone();
    let file = match crate::api::spawn_blocking_with_caller(move || {
        open_original(&state, &raw, &request_headers, remove_location, head_only)
    })
    .await
    {
        Ok(Ok(file)) => file,
        Ok(Err(error)) => return error.into_response(),
        Err(error) => {
            return ApiError::internal(format!("api worker failed: {error}")).into_response();
        }
    };
    build_response(file, &headers)
}

fn body_range(body: OriginalBody, start: u64, length: u64) -> Body {
    match body {
        OriginalBody::File(file) => stream_range(file, start, length),
        OriginalBody::Bytes(bytes) => {
            let s = usize::try_from(start).unwrap_or(bytes.len());
            let e = s
                .saturating_add(usize::try_from(length).unwrap_or(0))
                .min(bytes.len());
            Body::from(bytes[s..e].to_vec())
        }
    }
}

fn build_response(file: OriginalFile, headers: &HeaderMap) -> Response {
    let etag = HeaderValue::from_str(&file.etag).expect("etag is ASCII");
    let not_modified = file.mime.is_none();
    // `If-Range` only honours the range while the validator still matches.
    let range_allowed = headers
        .get(header::IF_RANGE)
        .is_none_or(|value| value.to_str().is_ok_and(|text| text.trim() == file.etag));
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .filter(|_| range_allowed)
        .map_or(RangeSpec::Full, |value| parse_range(value, file.len));

    let mut response = match range {
        _ if not_modified => empty(StatusCode::NOT_MODIFIED),
        RangeSpec::Unsatisfiable => {
            let mut response = empty(StatusCode::RANGE_NOT_SATISFIABLE);
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{}", file.len)).expect("ASCII"),
            );
            response
        }
        RangeSpec::Partial { start, end } => {
            let length = end - start + 1;
            let mut response = Response::new(body_range(file.body, start, length));
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {start}-{end}/{}", file.len)).expect("ASCII"),
            );
            response
                .headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
            response
        }
        RangeSpec::Full => {
            let mut response = Response::new(body_range(file.body, 0, file.len));
            response
                .headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(file.len));
            response
        }
    };
    let has_body_type = response_has_body_type(response.status());
    let out = response.headers_mut();
    harden(out, file.active);
    if has_body_type && let Some(mime) = file.mime {
        out.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    }
    out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    out.insert(header::ETAG, etag);
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if file.protected {
            "no-store"
        } else {
            "private, max-age=3600"
        }),
    );
    response
}

fn response_has_body_type(status: StatusCode) -> bool {
    status == StatusCode::OK || status == StatusCode::PARTIAL_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_forms() {
        assert_eq!(
            parse_range("bytes=0-9", 100),
            RangeSpec::Partial { start: 0, end: 9 }
        );
        assert_eq!(
            parse_range("bytes=90-", 100),
            RangeSpec::Partial { start: 90, end: 99 }
        );
        assert_eq!(
            parse_range("bytes=-10", 100),
            RangeSpec::Partial { start: 90, end: 99 }
        );
        assert_eq!(
            parse_range("bytes=-500", 100),
            RangeSpec::Partial { start: 0, end: 99 }
        );
        assert_eq!(
            parse_range("bytes=50-5000", 100),
            RangeSpec::Partial { start: 50, end: 99 }
        );
        assert_eq!(parse_range("bytes=100-", 100), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=9-3", 100), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", 100), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=abc", 100), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-1", 0), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("items=0-1", 100), RangeSpec::Full);
        assert_eq!(parse_range("bytes=0-1,5-6", 100), RangeSpec::Full);
        // RFC 9110: a Range value that is not `unit=spec` is ignored, not a 416.
        assert_eq!(parse_range("garbage", 100), RangeSpec::Full);
        assert_eq!(parse_range("bytes", 100), RangeSpec::Full);
    }

    #[test]
    fn sniffs_webp_png_jpeg_gif() {
        let mut webp = b"RIFF\x10\0\0\0WEBPVP8 ".to_vec();
        webp.extend_from_slice(&[0; 8]);
        assert_eq!(sniff_image_mime(&webp), Some("image/webp"));
        assert_eq!(
            sniff_image_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0]),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image_mime(b"GIF89a.."), Some("image/gif"));
        assert_eq!(
            sniff_image_mime(b"II\x2a\x00\x10\0\0\0CR\x02\x00"),
            Some("image/x-canon-cr2")
        );
        assert_eq!(
            sniff_container(b"\0\0\0\x18ftypcrx \0\0\0\0crx isom"),
            Some("image/x-canon-cr3")
        );
        assert_eq!(
            sniff_image_mime(b"FUJIFILMCCD-RAW 0201"),
            Some("image/x-fuji-raf")
        );
        assert_eq!(
            sniff_image_mime(b"IIRO\x08\0\0\0"),
            Some("image/x-olympus-orf")
        );
        assert_eq!(
            sniff_image_mime(b"II\x55\x00\x08\0\0\0"),
            Some("image/x-panasonic-rw2")
        );
        assert_eq!(sniff_image_mime(b"hello world"), None);
    }

    #[test]
    fn extension_mime_table() {
        for (ext, mime) in [
            ("jpg", "image/jpeg"),
            ("avif", "image/avif"),
            ("heic", "image/heic"),
            ("dng", "image/x-adobe-dng"),
            ("cr2", "image/x-canon-cr2"),
            ("cr3", "image/x-canon-cr3"),
            ("nef", "image/x-nikon-nef"),
            ("arw", "image/x-sony-arw"),
            ("orf", "image/x-olympus-orf"),
            ("rw2", "image/x-panasonic-rw2"),
            ("pef", "image/x-pentax-pef"),
            ("raf", "image/x-fuji-raf"),
            ("srw", "image/x-samsung-srw"),
            ("mov", "video/quicktime"),
            ("mkv", "video/x-matroska"),
            ("m4a", "audio/mp4"),
            ("pdf", "application/pdf"),
            ("xyz", "application/octet-stream"),
        ] {
            assert_eq!(mime_for_ext(ext), mime);
        }
        for ext in [
            "svg", "svgz", "html", "htm", "xhtml", "js", "mjs", "cjs", "css", "xml", "SVG",
        ] {
            assert!(is_active_ext(ext), "{ext}");
            assert_eq!(
                mime_for_ext(&ext.to_ascii_lowercase()),
                "application/octet-stream"
            );
        }
        assert!(!is_active_ext("png"));
    }

    fn media(name: &str, ext: &str) -> ItemMedia {
        ItemMedia {
            id: phoenix_core::ItemId(1),
            eagle_id: "EAGLE0000001".into(),
            name: name.into(),
            ext: ext.into(),
            kind: phoenix_core::MediaKind::Image,
        }
    }

    #[test]
    fn find_original_probes_the_exact_name_and_falls_back_to_a_scan() {
        let dir = tempfile::tempdir().expect("dir");
        let info = &dir.path().join("info");
        std::fs::create_dir(info).expect("info");
        std::fs::write(info.join("metadata.json"), b"{}").expect("meta");
        std::fs::write(info.join("pic_thumbnail.png"), b"t").expect("thumb");
        std::fs::write(info.join("pic.png"), b"p").expect("pic");
        std::fs::write(info.join("other.PNG"), b"o").expect("other");

        // Exact `<name>.<ext>`.
        assert_eq!(
            find_original(info, &media("pic", "png")),
            Some(info.join("pic.png"))
        );
        // Renamed on disk: the first file with the item's extension (case-insensitive).
        assert_eq!(
            find_original(info, &media("renamed", "png")),
            Some(info.join("other.PNG"))
        );
        // A directory named like the original is not a file, so the scan decides.
        std::fs::create_dir(info.join("dir.png")).expect("dir.png");
        assert_eq!(
            find_original(info, &media("dir", "png")),
            Some(info.join("other.PNG"))
        );
        // Names that are not one plain component never take the direct probe.
        std::fs::write(dir.path().join("escape.png"), b"x").expect("escape");
        assert_ne!(
            find_original(info, &media("../escape", "png")),
            Some(info.join("../escape.png"))
        );
        // Drive-relative names (`C:clip`) would make `join` drop the item directory on Windows.
        assert_eq!(
            find_original(info, &media("C:pic", "png")),
            Some(info.join("other.PNG"))
        );

        // One non-metadata, non-thumbnail file is the original whatever its name.
        let lone = tempfile::tempdir().expect("lone");
        std::fs::write(lone.path().join("metadata.json"), b"{}").expect("meta");
        std::fs::write(lone.path().join("x_thumbnail.png"), b"t").expect("thumb");
        std::fs::write(lone.path().join("clip.bin"), b"c").expect("clip");
        assert_eq!(
            find_original(lone.path(), &media("gone", "mp4")),
            Some(lone.path().join("clip.bin"))
        );
    }
}
