//! Convert the selection once, on a worker. The tagger expects external ids,
//! one per line, and filters the list before applying its eligibility limit.

use super::{Install, PassKind, path_env};
use crate::plugin_jobs::JobRecord;
use phoenix_core::ItemId;
use phoenix_db::PhoenixDb;
use serde::Deserialize;
use std::collections::HashSet;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
mod tests;

pub(super) const VARIABLE: &str = "AUTOTAG_SCOPE_IDS";
const UPDATE: &str = "Update the Autotagger to run it on selected files.";
const MISMATCH: &str =
    "This checkpoint does not match the saved selection. Start a new pass with the files you want.";

/// Earlier installations can have the base interface without both list filters.
/// Check the actual consumer too, since ignoring the variable would tag every item.
pub(super) fn supported(install: &Install, kind: PassKind) -> bool {
    let script = match kind {
        PassKind::Image => "image/local_pass.py",
        PassKind::Video => "video/run_videos.py",
        PassKind::Malform => return false,
    };
    let code = install.code();
    install.has_runner_interface()
        && std::fs::read_to_string(code.join("runner_iface.py")).is_ok_and(|s| {
            s.contains("def scope_ids(")
                && s.contains("def in_scope(")
                && s.lines()
                    .any(|l| l.contains("os.environ") && l.contains(VARIABLE))
        })
        && std::fs::read_to_string(code.join(script)).is_ok_and(|s| {
            s.lines().any(|l| {
                l.split('#')
                    .next()
                    .is_some_and(|line| line.contains("RI.in_scope("))
            })
        })
}

pub(super) fn require_support(install: &Install, kind: PassKind) -> Result<(), String> {
    supported(install, kind)
        .then_some(())
        .ok_or_else(|| UPDATE.into())
}

pub(super) fn write_ids(
    database: &Path,
    library: &Path,
    mut ids: Vec<ItemId>,
    file: &mut std::fs::File,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    if ids.is_empty() {
        return Err("Select one or more files before starting.".into());
    }
    ids.sort_unstable_by_key(|id| id.0);
    ids.dedup();
    let reader = PhoenixDb::open_reader(database).map_err(|e| e.to_string())?;
    let sql = |e| format!("Could not read the selection. {e}");
    let tx = reader.conn().unchecked_transaction().map_err(sql)?;
    let root: String = tx
        .query_row(
            "SELECT value FROM schema_meta WHERE key='library_root'",
            [],
            |r| r.get(0),
        )
        .map_err(sql)?;
    if Path::new(&root) != library {
        return Err("The open library changed. Select the files again.".into());
    }
    let mut find = tx
        .prepare("SELECT eagle_id FROM items WHERE id=?1 AND trashed_at_ms IS NULL")
        .map_err(sql)?;
    let mut output = BufWriter::new(file);
    let io = |e| format!("Could not save the selection. {e}");
    for id in ids {
        if cancelled.load(Ordering::Acquire) {
            return Err("The selection run was cancelled.".into());
        }
        let external: String = find
            .query_row([id.0], |row| row.get(0))
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    "A selected file was removed or trashed. Refresh the selection.".into()
                }
                _ => sql(e),
            })?;
        if external.is_empty()
            || external.trim() != external
            || external.chars().any(char::is_control)
        {
            return Err("A selected file has an ID the tagger cannot read.".into());
        }
        writeln!(output, "{external}").map_err(io)?;
    }
    output.flush().map_err(io)
}

#[derive(Deserialize)]
struct Checkpoint {
    library: std::path::PathBuf,
    #[serde(default)]
    part: usize,
    parts: Option<usize>,
    total: Option<usize>,
}

#[derive(Deserialize)]
struct ListedItem {
    id: String,
}

/// After the list stage the runner trusts its on-disk work lists without
/// consulting the scope again. A different manual pass can replace them.
pub(super) fn check_resume(
    install: &Install,
    record: &JobRecord,
    input: Option<&Path>,
) -> Result<(), String> {
    let spec = &record.spec;
    let saved = path_env(spec, VARIABLE);
    if input.is_none() && saved.is_none() {
        return Ok(());
    }
    let input = input.filter(|p| Some(*p) == saved).ok_or(MISMATCH)?;
    let kind = PassKind::from_key(&spec.kind).ok_or(MISMATCH)?;
    require_support(install, kind)?;
    let state = kind.state_file(install);
    let listing = matches!(record.progress.stage.as_str(), "" | "list");
    let bytes = match std::fs::read(&state) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && listing => return Ok(()),
        Err(_) => return Err(MISMATCH.into()),
    };
    let state_json: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| MISMATCH)?;
    // A failure before the new pass bound its library can leave the old
    // completed checkpoint in place. Python would exit successfully on it.
    if state_json.get("cleanup").is_some() {
        return Err(MISMATCH.into());
    }
    // Python skips stages by key presence, even if the value is null.
    // Only an absent list key with no later stage is a pre-list checkpoint.
    let has_list = match state_json.get("list") {
        Some(serde_json::Value::String(s)) if !s.is_empty() => true,
        Some(_) => return Err(MISMATCH.into()),
        None => {
            let fields = state_json.as_object().ok_or(MISMATCH)?;
            if fields
                .keys()
                .any(|k| !matches!(k.as_str(), "library" | "parts" | "part" | "total"))
            {
                return Err(MISMATCH.into());
            }
            false
        }
    };
    let checkpoint: Checkpoint = serde_json::from_value(state_json).map_err(|_| MISMATCH)?;
    if Some(checkpoint.library.as_path()) != path_env(spec, "AUTOTAG_EXPECTED_LIBRARY") {
        return Err(MISMATCH.into());
    }
    if !has_list {
        // A pause before the list was committed will rebuild it with the same input.
        return listing.then_some(()).ok_or_else(|| MISMATCH.into());
    }
    let ids = std::fs::read_to_string(input).map_err(|_| MISMATCH)?;
    let mut allowed: HashSet<&str> = ids.lines().collect();
    let limit = spec
        .env
        .iter()
        .find(|(key, _)| key == "AUTOTAG_LIMIT")
        .map(|(_, n)| n.parse::<usize>())
        .transpose()
        .map_err(|_| MISMATCH)?
        .filter(|&n| n != 0)
        .unwrap_or(allowed.len())
        .min(allowed.len());
    let parts = checkpoint.parts.unwrap_or(1);
    let total = checkpoint.total.unwrap_or(limit);
    if checkpoint.part >= parts || parts > total.max(1) || total > limit {
        return Err(MISMATCH.into());
    }
    let dir = state.parent().ok_or(MISMATCH)?;
    // Each previous batch contained at least one item. The image tagger can
    // legitimately prune a list when a thumbnail is unreadable.
    let mut remaining = total.checked_sub(checkpoint.part).ok_or(MISMATCH)?;
    for part in checkpoint.part..parts {
        let file = if part == checkpoint.part {
            dir.join("todo.json")
        } else {
            dir.join(format!("todo.json.{part}"))
        };
        let rows: Vec<ListedItem> =
            serde_json::from_slice(&std::fs::read(file).map_err(|_| MISMATCH)?)
                .map_err(|_| MISMATCH)?;
        remaining = remaining.checked_sub(rows.len()).ok_or(MISMATCH)?;
        if rows.iter().any(|row| !allowed.remove(row.id.as_str())) {
            return Err(MISMATCH.into());
        }
    }
    Ok(())
}
