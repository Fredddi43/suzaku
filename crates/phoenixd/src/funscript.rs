//! `GET` / `POST /api/item/funscript`: the funscript a video plays with, for the phone.
//!
//! Resolution order is manual (a library item the user chose, a script the phone uploaded or a
//! file the desktop picked) over a file next to the video (`<name>.funscript` plus axis siblings
//! `<name>.<axis>.funscript`) over a funscript item in the same library folder. `<name>` is the
//! catalog name, then the original's file stem when it differs. A chosen script that is missing
//! or invalid answers 404 / 403 instead of falling back. Choices and the
//! per-video offset / invert are kept in the `funscript_links` table; an uploaded script is kept
//! in the library data directory under `funscripts/<itemId>.funscript`.
//!
//! Responses use the same JSend envelope as every other `/api/*` route, so the body described in
//! the contract is under `data`.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::Response,
};
use phoenix_core::{Item, ItemId, now_ms};
use phoenix_db::funscript::{
    FunscriptLink, LibraryScript, LinkTarget, clear_target,
    funscripts_in_video_folders_excluding_folders, get_link, get_pool_script,
    is_pool_script_unlocked, is_valid_pool_hash, pool_path,
    search_pool_funscripts_excluding_folders, set_settings, set_target,
};
use phoenix_db::items::ItemRepository;
use phoenix_media::funscript::{self, Funscript, MAIN_AXIS, MAX_FUNSCRIPT_BYTES, Source, parse};
use serde_json::{Value, json};

use crate::api::{
    ApiError, item_id_from_json, item_info_dirs, lock_db_writable, read_db, read_library_root,
    require_writable, resolve_item, run_json, snapshot, storage,
};
use crate::state::DaemonState;

/// Largest POST body (a script uploaded from the phone).
pub const MAX_FUNSCRIPT_POST_BYTES: usize = 32 * 1024 * 1024;

/// Where a script's bytes come from.
#[derive(Debug, Clone)]
enum Location {
    /// A path the daemon built itself (a phone upload under the library data folder).
    Path(PathBuf),
    /// A path that came from disk or the database: it may only be read when it is a plain file
    /// (no symlink) that resolves inside `root`. `root` is `None` when there is nothing to
    /// contain it in (a desktop-picked file and no adopted library), which fails closed.
    Confined {
        path: PathBuf,
        root: Option<PathBuf>,
    },
    LibraryItem(ItemId),
}

type Candidate = funscript::Candidate<Location>;
type Resolved = funscript::Resolution<Location>;

/// The stored upload file name for a video: `<id>.funscript`.
fn upload_name(video: ItemId) -> String {
    format!("{}.funscript", video.0)
}

/// An upload name from the database is only trusted when it is a bare `<digits>.funscript`.
fn safe_upload_name(name: &str) -> bool {
    name.strip_suffix(".funscript")
        .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
}

// Keep filesystem permission denials fatal even on an optional axis.
fn file_error(error: std::io::Error) -> ApiError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => ApiError::forbidden("funscript access denied"),
        std::io::ErrorKind::NotFound => ApiError::not_found("funscript file not found"),
        _ => ApiError::internal(format!("read funscript: {error}")),
    }
}

fn read_capped(path: &FsPath) -> Result<Vec<u8>, ApiError> {
    let meta = std::fs::metadata(path).map_err(file_error)?;
    if !meta.is_file() || meta.len() > MAX_FUNSCRIPT_BYTES as u64 {
        return Err(ApiError::not_found(
            "funscript file is missing or too large",
        ));
    }
    std::fs::read(path).map_err(file_error)
}

/// The canonical path of `path` when it is a plain file (not a symlink or junction) that stays
/// inside `root`; 403 otherwise, before any byte is read. This is the funscript counterpart of
/// the containment the sibling media routes apply to originals and thumbnails.
fn confine(path: &FsPath, root: Option<&FsPath>) -> Result<PathBuf, ApiError> {
    let escape = || ApiError::forbidden("funscript is outside the library");
    let root = root
        .and_then(|root| root.canonicalize().ok())
        .ok_or_else(escape)?;
    phoenix_db::layout::require_plain(path).map_err(|_| escape())?;
    let canonical = path.canonicalize().map_err(file_error)?;
    if canonical.starts_with(&root) {
        Ok(canonical)
    } else {
        Err(escape())
    }
}

/// The original file of a library item, searched in the item's own directories.
fn library_item_path(state: &DaemonState, id: ItemId) -> Result<PathBuf, ApiError> {
    let item = {
        let db = read_db(state)?;
        let _view = snapshot(&db)?;
        crate::api::ensure_item_unlocked(state, &db, crate::api::current_session_id(), id)?;
        db.get_item(id)
            .map_err(storage)?
            .ok_or_else(|| ApiError::not_found("funscript item not found"))?
    };
    for dir in item_info_dirs(state, &item)? {
        if let Some(path) = crate::original::find_original(&dir, &(&item).into()) {
            return confine(&path, Some(&dir));
        }
    }
    Err(ApiError::not_found("funscript item has no file"))
}

fn read_candidate(state: &DaemonState, candidate: &Candidate) -> Result<Funscript, ApiError> {
    let path = match &candidate.location {
        Location::Path(path) => path.clone(),
        Location::Confined { path, root } => confine(path, root.as_deref())?,
        Location::LibraryItem(id) => library_item_path(state, *id)?,
    };
    let bytes = read_capped(&path)?;
    parse(&bytes).map_err(|e| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{}: {e}", candidate.name),
        )
    })
}

/// What the directory search found: the sidecars, and the names a script of the video may use.
struct Discovery {
    sidecars: Vec<Candidate>,
    stems: Vec<String>,
}

/// Files next to the video across all `info_dirs(eagle_id)` (`uploads/<id>.info` first, then
/// `images/<id>.info`). Resolves the video's original stem from whichever directory holds the
/// media file so a fallback sidecar in `uploads/<id>.info` is found even when the video itself
/// lives in a read-only `images/<id>.info`.
fn sidecar_candidates(state: &DaemonState, item: &Item) -> Result<Discovery, ApiError> {
    let dirs = item_info_dirs(state, item)?;
    let mut original_stem: Option<String> = None;
    let mut listed: Vec<(PathBuf, Vec<String>)> = Vec::with_capacity(dirs.len());
    for dir in dirs {
        // Probe the directory first. find_original treats a failed scan as a missing original.
        let names = funscript::sidecar_names(&dir).map_err(file_error)?;
        if original_stem.is_none()
            && !names.is_empty()
            && let Some(original) = crate::original::find_original(&dir, &item.into())
        {
            original_stem = original
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string);
        }
        listed.push((dir, names));
    }
    let stems = funscript::video_stems(Some(&item.name), original_stem.as_deref());
    for (dir, names) in listed {
        if names.is_empty() {
            continue;
        }
        let sidecars = funscript::sidecar_candidates(&stems, &names, |name| Location::Confined {
            path: dir.join(name),
            root: Some(dir.clone()),
        });
        if !sidecars.is_empty() {
            return Ok(Discovery { sidecars, stems });
        }
    }
    Ok(Discovery {
        sidecars: Vec::new(),
        stems,
    })
}

fn manual_candidate(
    state: &DaemonState,
    link: Option<&FunscriptLink>,
) -> Result<Option<Candidate>, ApiError> {
    let Some(link) = link else { return Ok(None) };
    let invalid = || ApiError::forbidden("invalid funscript target");
    let (location, fallback) = match &link.target {
        // ON DELETE SET NULL leaves a name behind. Clear removes the name too.
        None if link.display_name.is_some() => {
            return Err(ApiError::not_found("chosen funscript is missing"));
        }
        None => return Ok(None),
        Some(LinkTarget::Library(id)) => (Location::LibraryItem(*id), "funscript".to_owned()),
        Some(LinkTarget::Upload(stored)) => {
            if !safe_upload_name(stored) {
                return Err(invalid());
            }
            let data = state.uploads_parent().ok_or_else(invalid)?;
            let path = phoenix_db::funscript::upload_path(data, link.item_id, stored)
                .ok_or_else(invalid)?;
            (Location::Path(path), stored.clone())
        }
        Some(LinkTarget::Pool(hash)) => {
            if !is_valid_pool_hash(hash) {
                return Err(invalid());
            }
            let session_id = crate::api::current_session_id();
            let db = read_db(state)?;
            let locked_folders = state
                .locked_folder_ids_for(&db, session_id)
                .map_err(storage)?;
            if !is_pool_script_unlocked(db.conn(), hash, &locked_folders).map_err(storage)? {
                return Err(ApiError::forbidden("funscript belongs to a locked folder"));
            }
            let data = state.uploads_parent().ok_or_else(invalid)?;
            let path = pool_path(data, hash).ok_or_else(invalid)?;
            (Location::Path(path), format!("{hash}.funscript"))
        }
        Some(LinkTarget::File(path)) => {
            // Only serve a desktop pick from inside the adopted library.
            let path = PathBuf::from(path);
            if !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("funscript"))
            {
                return Err(invalid());
            }
            let file = path
                .file_name()
                .ok_or_else(invalid)?
                .to_string_lossy()
                .into_owned();
            let db = read_db(state)?;
            let root = read_library_root(&db)?.map(PathBuf::from);
            (Location::Confined { path, root }, file)
        }
    };
    let name = link.display_name.clone().unwrap_or(fallback);
    Ok(Some(Candidate::manual(name, location)))
}

fn resolve(
    state: &DaemonState,
    link: Option<&FunscriptLink>,
    folder_scripts: &[LibraryScript],
    discover: impl FnOnce() -> Result<Discovery, ApiError>,
) -> Result<Option<Resolved>, ApiError> {
    // Folder items match the same names the directory search settled on.
    let stems = std::cell::RefCell::new(Vec::new());
    funscript::resolve(
        manual_candidate(state, link)?,
        || {
            let found = discover()?;
            *stems.borrow_mut() = found.stems;
            Ok(found.sidecars)
        },
        || {
            Ok(funscript::library_candidates(
                &stems.borrow(),
                folder_scripts
                    .iter()
                    .map(|s| (s.name.as_str(), Location::LibraryItem(s.id))),
            ))
        },
        |candidate| read_candidate(state, candidate),
        |error| error.status == StatusCode::FORBIDDEN,
    )
}

fn resolved_json(resolved: &Resolved, link: Option<&FunscriptLink>) -> Value {
    let source = match resolved.source {
        Source::Manual => "manual",
        Source::Sidecar => "sidecar",
        Source::Library => "library",
    };
    let mut axes: serde_json::Map<String, Value> = resolved
        .axes
        .iter()
        .map(|(axis, script)| (axis.clone(), script.to_json()))
        .collect();
    axes.insert(MAIN_AXIS.to_owned(), resolved.main.to_json());
    let library_item_id = match resolved.candidate.location {
        Location::LibraryItem(id) => Some(id.0.to_string()),
        _ => None,
    };
    json!({
        "source": source,
        "name": resolved.candidate.name,
        "libraryItemId": library_item_id,
        "offsetMs": link.map_or(0, |l| l.offset_ms),
        "inverted": link.is_some_and(|l| l.inverted),
        "axes": axes,
    })
}

/// Reads the item, its link row and the funscript items of its folders in one DB visit.
fn load_context(
    state: &DaemonState,
    raw: &str,
) -> Result<(Item, Option<FunscriptLink>, Vec<LibraryScript>), ApiError> {
    let session_id = crate::api::current_session_id();
    let db = read_db(state)?;
    let _view = snapshot(&db)?;
    let item = resolve_item(&db, raw)?
        .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
    crate::api::ensure_item_unlocked(state, &db, session_id, item.id)?;
    let link = get_link(db.conn(), item.id).map_err(storage)?;
    let locked_folders = state
        .locked_folder_ids_for(&db, session_id)
        .map_err(storage)?;
    let scripts =
        funscripts_in_video_folders_excluding_folders(db.conn(), item.id, &locked_folders)
            .map_err(storage)?;
    Ok((item, link, scripts))
}

fn answer(state: &DaemonState, raw: &str) -> Result<Value, ApiError> {
    let (item, link, scripts) = load_context(state, raw)?;
    let resolved = resolve(state, link.as_ref(), &scripts, || {
        sidecar_candidates(state, &item)
    })?
    .ok_or_else(|| ApiError::not_found("no funscript"))?;
    Ok(resolved_json(&resolved, link.as_ref()))
}

/// `GET /api/funscript/pool` — lock-aware list of main-axis scripts in the invisible pool.
pub async fn list_funscript_pool(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    run_json(move || {
        let session_id = crate::api::current_session_id();
        let needle = params.get("q").map(String::as_str).unwrap_or("");
        let limit = params
            .get("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(200)
            .clamp(1, 500);
        let db = read_db(&state)?;
        let _view = snapshot(&db)?;
        let locked_folders = state
            .locked_folder_ids_for(&db, session_id)
            .map_err(storage)?;
        let rows =
            search_pool_funscripts_excluding_folders(db.conn(), needle, limit, &locked_folders)
                .map_err(storage)?;
        let scripts: Vec<Value> = rows
            .into_iter()
            .map(|r| {
                json!({
                    "id": format!("pool:{}", r.hash),
                    "hash": r.hash,
                    "name": r.original_name,
                    "durationMs": r.duration_ms,
                })
            })
            .collect();
        Ok(json!({ "scripts": scripts }))
    })
    .await
}

/// `GET /api/item/funscript?id=`
pub async fn item_funscript(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    run_json(move || {
        let raw = params
            .get("id")
            .map(String::as_str)
            .ok_or_else(|| ApiError::bad_request("missing id"))?;
        answer(&state, raw)
    })
    .await
}

/// `POST /api/item/funscript`
pub async fn set_item_funscript(
    State(state): State<DaemonState>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || set_impl(&state, &body)).await
}

fn set_impl(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    require_writable(state)?;
    let raw = item_id_from_json(body).ok_or_else(|| ApiError::bad_request("missing item id"))?;
    let offset = match body.get("offsetMs") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .filter(|o| o.abs() <= i64::from(phoenix_db::funscript::MAX_OFFSET_MS))
                .ok_or_else(|| {
                    ApiError::bad_request("offsetMs must be an integer within ten minutes")
                })? as i32,
        ),
    };
    let inverted = match body.get("inverted") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err(ApiError::bad_request("inverted must be true or false")),
    };
    let clear = body.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let raw_pool_hash = match body.get("poolHash") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(_) => return Err(ApiError::bad_request("poolHash must be a hex string")),
    };
    let raw_library_pick = match body.get("libraryItemId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(_) => return Err(ApiError::bad_request("libraryItemId must be an item id")),
    };
    let (pool_pick, library_pick) = match (raw_pool_hash, raw_library_pick) {
        (Some(_), Some(_)) => {
            return Err(ApiError::bad_request(
                "send one of poolHash, libraryItemId, script or clear",
            ));
        }
        (Some(hash), None) => (Some(hash), None),
        (None, Some(pick)) if pick.starts_with("pool:") => {
            (Some(pick.trim_start_matches("pool:").to_string()), None)
        }
        (None, pick) => (None, pick),
    };
    let upload = body.get("script").filter(|v| !v.is_null());
    let modes = usize::from(clear)
        + usize::from(pool_pick.is_some())
        + usize::from(library_pick.is_some())
        + usize::from(upload.is_some());
    if modes > 1 {
        return Err(ApiError::bad_request(
            "send one of poolHash, libraryItemId, script or clear",
        ));
    }
    if let Some(axis) = body.get("axis").and_then(Value::as_str)
        && axis != MAIN_AXIS
    {
        return Err(ApiError::bad_request("only the main axis can be uploaded"));
    }

    // Validate and write the uploaded file before touching the database.
    let stored = match upload {
        Some(script) => {
            let bytes = serde_json::to_vec(script)
                .map_err(|e| ApiError::bad_request(format!("script is not JSON: {e}")))?;
            let parsed = parse(&bytes).map_err(|e| ApiError::bad_request(e.to_string()))?;
            Some(parsed)
        }
        None => None,
    };

    let session_id = crate::api::current_session_id();
    let db = lock_db_writable(state)?;
    let item = resolve_item(&db, &raw)?
        .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
    crate::api::ensure_item_unlocked(state, &db, session_id, item.id)?;
    let conn = db.conn();
    let now = now_ms();
    if let Some(hash) = pool_pick {
        if !is_valid_pool_hash(&hash) {
            return Err(ApiError::bad_request("invalid poolHash"));
        }
        let locked_folders = state
            .locked_folder_ids_for(&db, session_id)
            .map_err(storage)?;
        if !is_pool_script_unlocked(conn, &hash, &locked_folders).map_err(storage)? {
            return Err(ApiError::forbidden("funscript belongs to a locked folder"));
        }
        let row = get_pool_script(conn, &hash)
            .map_err(storage)?
            .ok_or_else(|| ApiError::not_found("pool funscript not found"))?;
        let display = format!("{}.funscript", row.original_name);
        set_target(conn, item.id, &LinkTarget::Pool(hash), &display, now).map_err(storage)?;
    }
    if let Some(pick) = library_pick {
        let target = resolve_item(&db, &pick)?
            .ok_or_else(|| ApiError::not_found(format!("item {pick} not found")))?;
        crate::api::ensure_item_unlocked(state, &db, session_id, target.id)?;
        if !target.ext.eq_ignore_ascii_case("funscript") {
            return Err(ApiError::bad_request(
                "that library item is not a funscript",
            ));
        }
        set_target(
            conn,
            item.id,
            &LinkTarget::Library(target.id),
            &target.name,
            now,
        )
        .map_err(storage)?;
    }
    if let Some(parsed) = stored {
        let file = upload_name(item.id);
        let path = state
            .uploads_parent()
            .and_then(|data| phoenix_db::funscript::upload_path(data, item.id, &file))
            .ok_or_else(|| ApiError::internal("no safe script storage for this library"))?;
        let dir = path
            .parent()
            .ok_or_else(|| ApiError::internal("missing script directory"))?;
        std::fs::create_dir_all(dir)
            .map_err(|e| ApiError::internal(format!("create funscripts dir: {e}")))?;
        let json = serde_json::to_vec(&parsed.to_json())
            .map_err(|e| ApiError::internal(format!("encode funscript: {e}")))?;
        phoenix_core::atomic_fs::write(
            &path,
            &json,
            phoenix_core::atomic_fs::WriteOptions::FILE_SYNCED,
        )
        .map_err(|e| ApiError::internal(format!("store funscript: {e}")))?;
        let display = body
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map_or_else(|| file.clone(), |n| n.chars().take(200).collect());
        set_target(conn, item.id, &LinkTarget::Upload(file), &display, now).map_err(storage)?;
    }
    if clear {
        let previous = get_link(conn, item.id).map_err(storage)?;
        clear_target(conn, item.id).map_err(storage)?;
        if let (Some(LinkTarget::Upload(stored)), Some(data)) =
            (previous.and_then(|l| l.target), state.uploads_parent())
            && let Some(path) = phoenix_db::funscript::upload_path(data, item.id, &stored)
        {
            let _ = std::fs::remove_file(path);
        }
    }
    if offset.is_some() || inverted.is_some() {
        let current = get_link(conn, item.id).map_err(storage)?;
        let offset = offset.unwrap_or_else(|| current.as_ref().map_or(0, |l| l.offset_ms));
        let inverted = inverted.unwrap_or_else(|| current.as_ref().is_some_and(|l| l.inverted));
        set_settings(conn, item.id, offset, inverted, now).map_err(storage)?;
    }
    drop(db);
    answer(state, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_numeric_upload_names_are_trusted() {
        assert!(safe_upload_name("12.funscript"));
        assert!(!safe_upload_name("../12.funscript"));
        assert!(!safe_upload_name("a.funscript"));
        assert!(!safe_upload_name(".funscript"));
        assert!(!safe_upload_name("12.json"));
    }

    fn clip() -> Vec<String> {
        vec!["clip".to_owned()]
    }

    fn link(target: Option<LinkTarget>) -> FunscriptLink {
        FunscriptLink {
            item_id: ItemId(1),
            target,
            display_name: None,
            offset_ms: -80,
            inverted: true,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn invalid_and_deleted_choices_stop_before_sidecar_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let state = DaemonState::open_in_memory()
            .unwrap()
            .with_data_dir(dir.path());
        let no_discovery = || panic!("unexpected sidecar search");
        let mut deleted = link(None);
        deleted.display_name = Some("deleted.funscript".into());
        let error = resolve(&state, Some(&deleted), &[], no_discovery).unwrap_err();
        assert_eq!(error.status, StatusCode::NOT_FOUND);
        for target in [
            LinkTarget::Upload("../1.funscript".into()),
            LinkTarget::Upload("2.funscript".into()),
            LinkTarget::File("chosen.json".into()),
        ] {
            let error = resolve(&state, Some(&link(Some(target))), &[], no_discovery).unwrap_err();
            assert_eq!(error.status, StatusCode::FORBIDDEN);
        }
    }

    #[test]
    fn library_response_uses_the_first_matching_id_and_includes_every_axis() {
        let scripts = [("Clip", 5), ("clip", 4), ("clip.R1", 3), ("clip.R2", 2)];
        let result = funscript::resolve(
            None,
            || Ok(Vec::new()),
            || {
                Ok(funscript::library_candidates(
                    &clip(),
                    scripts.map(|(name, id)| (name, Location::LibraryItem(ItemId(id)))),
                ))
            },
            |_| parse(br#"{"actions":[{"at":0,"pos":17}]}"#),
            |_| false,
        )
        .unwrap()
        .unwrap();
        let data = resolved_json(&result, Some(&link(None)));
        assert_eq!(data["libraryItemId"], "5");
        assert_eq!(data["name"], "Clip.funscript");
        assert_eq!(data["source"], "library");
        assert_eq!(data["offsetMs"], -80);
        assert_eq!(data["inverted"], true);
        for axis in ["main", "roll", "pitch"] {
            assert!(data["axes"][axis]["actions"].is_array());
        }
    }

    #[test]
    fn a_denied_file_read_is_forbidden() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(file_error(denied).status, StatusCode::FORBIDDEN);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_sibling_is_forbidden_even_without_a_main() {
        let dir = tempfile::tempdir().unwrap();
        let state = DaemonState::open_in_memory().unwrap();
        let script = dir.path().join("clip.funscript");
        std::fs::write(&script, br#"{"actions":[{"at":0,"pos":17}]}"#).unwrap();
        std::os::unix::fs::symlink(&script, dir.path().join("clip.roll.funscript")).unwrap();
        for names in [
            vec!["clip.roll.funscript".into()],
            vec!["clip.funscript".into(), "clip.roll.funscript".into()],
        ] {
            let error = resolve(&state, Some(&link(None)), &[], || {
                Ok(Discovery {
                    sidecars: funscript::sidecar_candidates(&clip(), &names, |name| {
                        Location::Confined {
                            path: dir.path().join(name),
                            root: Some(dir.path().to_owned()),
                        }
                    }),
                    stems: clip(),
                })
            })
            .unwrap_err();
            assert_eq!(error.status, StatusCode::FORBIDDEN);
        }
    }

    #[test]
    fn forbidden_discovery_stops_before_a_matching_library_script() {
        let state = DaemonState::open_in_memory().unwrap();
        let scripts = [LibraryScript {
            id: ItemId(7),
            name: "clip".into(),
        }];
        let error = resolve(&state, None, &scripts, || {
            Err(file_error(std::io::ErrorKind::PermissionDenied.into()))
        })
        .unwrap_err();
        assert_eq!(error.status, StatusCode::FORBIDDEN);
    }

    #[test]
    fn a_dotted_file_stem_still_plays_under_a_shorter_catalog_name() {
        // Any short suffix counts as an axis, so `Title` alone reads `Title.v2.funscript`
        // as a `v2` sibling with no main.
        let state = DaemonState::open_in_memory().unwrap();
        for (catalog, stem) in [("Title", "Title.v2"), ("Movie", "Movie.1080p")] {
            let dir = tempfile::tempdir().unwrap();
            let name = format!("{stem}.funscript");
            std::fs::write(
                dir.path().join(&name),
                br#"{"actions":[{"at":0,"pos":17}]}"#,
            )
            .unwrap();
            let stems = funscript::video_stems(Some(catalog), Some(stem));
            let names = vec![name.clone()];
            let resolved = resolve(&state, None, &[], || {
                Ok(Discovery {
                    sidecars: funscript::sidecar_candidates(&stems, &names, |name| {
                        Location::Confined {
                            path: dir.path().join(name),
                            root: Some(dir.path().to_owned()),
                        }
                    }),
                    stems: stems.clone(),
                })
            })
            .unwrap()
            .expect(catalog);
            assert_eq!(
                (resolved.source, resolved.candidate.name.as_str()),
                (Source::Sidecar, name.as_str())
            );

            // The same name as a folder item: item 7 matched and was looked up, but this
            // state has no such catalog row.
            let scripts = [LibraryScript {
                id: ItemId(7),
                name: stem.into(),
            }];
            let result = resolve(&state, None, &scripts, || {
                Ok(Discovery {
                    sidecars: Vec::new(),
                    stems: stems.clone(),
                })
            });
            assert_eq!(result.unwrap_err().message, "funscript item not found");
        }
    }

    #[test]
    fn folder_items_match_the_file_stem_found_beside_the_original() {
        let state = DaemonState::open_in_memory().unwrap();
        let scripts = [LibraryScript {
            id: ItemId(7),
            name: "old".into(),
        }];
        let stems = vec!["new".to_owned(), "old".to_owned()];
        let result = resolve(&state, None, &scripts, || {
            Ok(Discovery {
                sidecars: Vec::new(),
                stems,
            })
        });
        // Item 7 matched and was looked up; this state has no such catalog row.
        assert_eq!(result.unwrap_err().message, "funscript item not found");
        let result = resolve(&state, None, &scripts, || {
            Ok(Discovery {
                sidecars: Vec::new(),
                stems: vec!["new".to_owned()],
            })
        });
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn load_context_excludes_locked_folder_funscripts_before_sql_limit() {
        let state = DaemonState::open_in_memory().unwrap();
        {
            let db = read_db(&state).unwrap();
            let conn = db.conn();
            // Folder 1: public shared folder; Folder 2: password-locked vault folder.
            conn.execute_batch(
                "INSERT INTO folders (id, name, sort_order, modified_at_ms) VALUES (1, 'Shared', 0, 1);
                 INSERT INTO folders (id, name, sort_order, modified_at_ms, eagle_extra_json)
                   VALUES (2, 'Vault', 1, 1, '{\"password\":\"secret\"}');
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                   VALUES (1, 'VID0000000001', 'clip', 'mp4', 'video', 1, 1);
                 INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 1, 0);
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                   VALUES (2, 'FS00000000002', 'clip', 'funscript', 'other', 1, 1);
                 INSERT INTO item_folders (item_id, folder_id, position) VALUES (2, 1, 1);",
            )
            .unwrap();
            // Insert 205 newer funscripts in both Shared and Vault: without pre-LIMIT SQL
            // exclusion, these 205 locked rows would crowd out the older unlocked item 2.
            for id in 3..=207u32 {
                conn.execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                     VALUES (?1, ?2, ?3, 'funscript', 'other', ?1, ?1)",
                    rusqlite::params![id, format!("FSLOCK{id:07}"), format!("locked_{id}")],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, 1, ?1)",
                    [id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, 2, ?1)",
                    [id],
                )
                .unwrap();
            }
        }
        let (_item, _link, scripts) = load_context(&state, "VID0000000001").unwrap();
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0].id, ItemId(2));
        assert_eq!(scripts[0].name, "clip");
    }

    #[test]
    fn sidecar_discovery_finds_fallback_sidecar_in_uploads_when_video_is_in_images() {
        let root = tempfile::tempdir().unwrap();
        let eagle_root = root.path().join("eagle.library");
        let data_dir = root.path().join("suzaku");
        let img_info = eagle_root.join("images").join("EAGLEFALLBK01.info");
        let up_info = data_dir.join("uploads").join("EAGLEFALLBK01.info");
        std::fs::create_dir_all(&img_info).unwrap();
        std::fs::create_dir_all(&up_info).unwrap();
        std::fs::write(img_info.join("disk_stem.mp4"), b"mp4").unwrap();
        std::fs::write(
            up_info.join("disk_stem.funscript"),
            br#"{"actions":[{"at":0,"pos":10},{"at":500,"pos":90}]}"#,
        )
        .unwrap();

        let state = DaemonState::open_in_memory()
            .unwrap()
            .with_data_dir(&data_dir);
        {
            let db = read_db(&state).unwrap();
            db.conn()
                .execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [eagle_root.to_string_lossy().as_ref()],
                )
                .unwrap();
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                     VALUES (1, 'EAGLEFALLBK01', 'Renamed Catalog Title', 'mp4', 'video', 1, 1)",
                    [],
                )
                .unwrap();
        }
        let body = answer(&state, "EAGLEFALLBK01").unwrap();
        assert_eq!(body["source"], "sidecar");
        assert_eq!(body["name"], "disk_stem.funscript");
    }

    #[test]
    fn pool_post_and_lock_aware_listing_work_and_respect_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let pool_dir = dir.path().join("funscripts").join("pool");
        std::fs::create_dir_all(&pool_dir).unwrap();
        let script_bytes = br#"{"actions":[{"at":0,"pos":20},{"at":1000,"pos":80}]}"#;
        let hash_open = "a".repeat(64);
        let hash_locked = "b".repeat(64);
        std::fs::write(
            pool_dir.join(format!("{hash_open}.funscript")),
            script_bytes,
        )
        .unwrap();
        std::fs::write(
            pool_dir.join(format!("{hash_locked}.funscript")),
            script_bytes,
        )
        .unwrap();

        let state = DaemonState::open_in_memory()
            .unwrap()
            .with_data_dir(dir.path());
        {
            let db = read_db(&state).unwrap();
            let c = db.conn();
            c.execute_batch(
                "INSERT INTO folders (id, name, sort_order, modified_at_ms) VALUES (1, 'Open', 0, 1);
                 INSERT INTO folders (id, name, sort_order, modified_at_ms, eagle_extra_json)
                   VALUES (2, 'Vault', 1, 1, '{\"password\":\"secret\"}');
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                   VALUES (1, 'VID0000000001', 'clip', 'mp4', 'video', 1, 1);
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                   VALUES (2, 'VID0000000002', 'secret_clip', 'mp4', 'video', 1, 1);
                 INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 1, 0), (2, 2, 0);",
            )
            .unwrap();
            for (h, name, matched) in [
                (&hash_open, "Public Script", Some(ItemId(1))),
                (&hash_locked, "Vault Script", Some(ItemId(2))),
            ] {
                phoenix_db::funscript::upsert_pool_script(
                    c,
                    &phoenix_db::funscript::PoolScriptRow {
                        hash: h.clone(),
                        original_name: name.into(),
                        axis: "main".into(),
                        group_key: String::new(),
                        creator_norm: String::new(),
                        series_norm: String::new(),
                        title_norm: String::new(),
                        date_ymd: None,
                        variant_flags: String::new(),
                        duration_ms: 1000,
                        metadata_duration_ms: None,
                        action_count: 2,
                        chapters_json: "[]".into(),
                        pauses_json: "[]".into(),
                        speed_env: vec![10],
                        matched_item_id: matched,
                        match_kind: Some("exact".into()),
                        created_at_ms: 1,
                        updated_at_ms: 1,
                    },
                )
                .unwrap();
            }
        }

        // Choosing a locked pool script is forbidden.
        let err = set_impl(
            &state,
            &json!({ "id": "VID0000000001", "poolHash": hash_locked }),
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);

        // Choosing an unlocked pool script via `libraryItemId: "pool:<hash>"` succeeds and resolves!
        let res = set_impl(
            &state,
            &json!({ "id": "VID0000000001", "libraryItemId": format!("pool:{hash_open}") }),
        )
        .unwrap();
        assert_eq!(res["source"], "manual");
        assert_eq!(res["name"], "Public Script.funscript");
    }
}
