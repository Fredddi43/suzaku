//! Renames are separate from JSON replacement. Save the actual filenames
//! before the first move so a resumed sync can finish a partial rename and
//! a backup includes the information needed to reverse it.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{
    BackupSet, Result, SyncError, file_ext, file_stem, is_plain_id, payload_name, plain_child,
    require_plain, safe_file_stem, write_atomic,
};
use crate::exporter::rename_guarded;
use phoenix_db::layout::sync_directory;

type Inventory = BTreeMap<String, u64>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Step {
    from: String,
    to: String,
    bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Batch {
    before_metadata: String,
    name: String,
    moves: Vec<Step>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u32,
    item: String,
    batches: Vec<Batch>,
}

#[derive(Serialize)]
pub(super) struct Plan {
    batch: Batch,
    start: usize,
}

fn invalid(message: &str) -> SyncError {
    SyncError::Invalid(message.into())
}

fn inventory(info: &Path) -> Result<Inventory> {
    require_plain(info)?;
    let mut files = Inventory::new();
    for entry in std::fs::read_dir(info)? {
        let entry = entry?;
        require_plain(&entry.path())?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().into_string().map_err(|_| {
            invalid("The item contains a filename that cannot be saved in its backup.")
        })?;
        if !name.eq_ignore_ascii_case("metadata.json") {
            files.insert(name, entry.metadata()?.len());
        }
    }
    Ok(files)
}

fn journal(dir: &Path, id: &str) -> Result<(std::path::PathBuf, Record)> {
    if !is_plain_id(id) {
        return Err(invalid("Invalid item ID for a rename backup."));
    }
    let path = plain_child(dir, &Path::new("renames").join(format!("{id}.json")))?;
    let record = if path.try_exists()? {
        let saved: Record = serde_json::from_slice(&std::fs::read(&path)?)
            .map_err(|_| invalid("The rename backup is unreadable."))?;
        if saved.version != 1 || saved.item != id {
            return Err(invalid(
                "The rename backup belongs to another item or version.",
            ));
        }
        saved
    } else {
        Record {
            version: 1,
            item: id.into(),
            batches: Vec::new(),
        }
    };
    Ok((path, record))
}

fn case_change(from: &str, to: &str) -> bool {
    from != to && from.to_lowercase() == to.to_lowercase()
}

fn temporary(from: &str, to: &str) -> String {
    let key = blake3::hash(format!("{from}\0{to}").as_bytes()).to_hex();
    format!(".sz-rename-{}", &key[..24])
}

fn is_thumbnail(name: &str) -> bool {
    file_stem(Path::new(name))
        .to_ascii_lowercase()
        .ends_with("_thumbnail")
}

/// Exact old names take precedence. When the old name was only a display
/// label, a single matching original is sufficient. Never substitute a
/// thumbnail for a missing original.
fn original<'a>(files: &'a Inventory, expected: &str, ext: &str) -> Result<&'a str> {
    if let Some((name, _)) = files.get_key_value(expected) {
        return Ok(name);
    }
    let mut possible = files.keys().filter(|name| {
        let path = Path::new(name);
        file_ext(path).eq_ignore_ascii_case(ext)
            && (!is_thumbnail(name)
                || name.eq_ignore_ascii_case(expected)
                || files.keys().any(|other| {
                    file_stem(Path::new(other)) == format!("{}_thumbnail", file_stem(path))
                }))
    });
    match (possible.next(), possible.next()) {
        (Some(name), None) => Ok(name),
        _ => Err(invalid("The item's original is missing or ambiguous.")),
    }
}

fn steps(files: &Inventory, old: &str, new: &str, ext: &str) -> Result<Vec<Step>> {
    if files.keys().any(|s| s.starts_with(".sz-rename-")) {
        return Err(invalid(
            "An incomplete file rename needs its original backup set.",
        ));
    }
    let old_stem = safe_file_stem(old);
    let expected = payload_name(&old_stem, ext)?;
    let target = payload_name(new, ext)?;
    let source = original(files, &expected, ext)?;
    let actual = file_stem(Path::new(source));
    let old_thumb = format!("{old_stem}_thumbnail");
    let actual_thumb = format!("{actual}_thumbnail");
    let mut pairs = vec![(source.to_owned(), target.clone())];
    for name in files.keys() {
        if name == source {
            continue;
        }
        let path = Path::new(name);
        let stem = file_stem(path);
        let suffix = file_ext(path);
        if matches!(
            suffix.to_ascii_lowercase().as_str(),
            "png" | "webp" | "jpg" | "jpeg"
        ) && (stem == actual_thumb || stem == old_thumb)
        {
            pairs.push((name.clone(), format!("{new}_thumbnail.{suffix}")));
            continue;
        }
        if !ext.eq_ignore_ascii_case("funscript") && suffix.eq_ignore_ascii_case("funscript") {
            if stem == actual || stem == old_stem {
                pairs.push((name.clone(), format!("{new}.{suffix}")));
            } else if let Some(axis) = stem
                .strip_prefix(actual)
                .and_then(|rest| rest.strip_prefix('.'))
                .or_else(|| {
                    stem.strip_prefix(old_stem.as_str())
                        .and_then(|rest| rest.strip_prefix('.'))
                })
                .filter(|a| !a.is_empty() && !a.contains('.'))
            {
                pairs.push((name.clone(), format!("{new}.{axis}.{suffix}")));
            }
        }
    }
    // A payload may be moving into its own sidecar's old name (or vice versa).
    if pairs
        .iter()
        .skip(1)
        .any(|(from, _)| from == &target || case_change(from, &target))
    {
        pairs.reverse();
    }
    let mut next = files.clone();
    let mut moves = Vec::new();
    for (from, to) in pairs {
        if from == to {
            continue;
        }
        let bytes = next
            .remove(&from)
            .ok_or_else(|| invalid("Missing rename source."))?;
        if next.contains_key(&to) {
            return Err(invalid("The new filename is already used by another file."));
        }
        let mut source = from;
        if case_change(&source, &to) {
            let via = temporary(&source, &to);
            moves.push(Step {
                from: source,
                to: via.clone(),
                bytes,
            });
            source = via;
        }
        next.insert(to.clone(), bytes);
        moves.push(Step {
            from: source,
            to,
            bytes,
        });
    }
    Ok(moves)
}

/// The backup lives on the library drive. Never execute a list of paths
/// supplied by it. Reconstruct the original directory in memory and check
/// that our own planner produces exactly the same moves.
fn remaining(files: &Inventory, batch: &Batch, old: &str, ext: &str) -> Result<usize> {
    let plain = |s: &str| {
        Path::new(s).file_name().is_some_and(|n| n == s)
            && !s.contains(['/', '\\', ':', '\0'])
            && !s.eq_ignore_ascii_case("metadata.json")
    };
    if batch.moves.len() > 64 || batch.moves.iter().any(|m| !plain(&m.from) || !plain(&m.to)) {
        return Err(invalid("Unsafe rename backup."));
    }
    'prefix: for count in 0..=batch.moves.len() {
        let mut original = files.clone();
        for step in batch.moves[..count].iter().rev() {
            if original.remove(&step.to) != Some(step.bytes)
                || original.insert(step.from.clone(), step.bytes).is_some()
            {
                continue 'prefix;
            }
        }
        if steps(&original, old, &batch.name, ext).is_ok_and(|moves| moves == batch.moves) {
            return Ok(count);
        }
    }
    Err(invalid(
        "The files of a partially renamed item changed. Check its backup before retrying.",
    ))
}

impl Plan {
    pub(super) fn inspect(
        info: &Path,
        old: &str,
        new: &str,
        ext: &str,
        digest: blake3::Hash,
        resumed: Option<&Path>,
        id: &str,
    ) -> Result<Self> {
        let files = inventory(info)?;
        let before_metadata = digest.to_hex().to_string();
        if let Some(dir) = resumed
            && let Some(last) = journal(dir, id)?.1.batches.pop()
            && last.before_metadata == before_metadata
        {
            if last.name != new {
                return Err(invalid(
                    "The requested name changed during an unfinished rename. Check the backup before retrying.",
                ));
            }
            let start = remaining(&files, &last, old, ext)?;
            return Ok(Self { batch: last, start });
        }
        let moves = steps(&files, old, new, ext)?;
        for step in &moves {
            if info.join(&step.to).is_dir() {
                return Err(invalid("A folder already uses the requested filename."));
            }
        }
        Ok(Self {
            batch: Batch {
                before_metadata,
                name: new.to_owned(),
                moves,
            },
            start: 0,
        })
    }

    fn record(&self, backup: &BackupSet, id: &str) -> Result<()> {
        if self.batch.moves.is_empty() {
            return Ok(());
        }
        let (path, mut record) = journal(&backup.dir, id)?;
        if record.batches.last() == Some(&self.batch) {
            return Ok(());
        }
        let parent = path
            .parent()
            .ok_or_else(|| invalid("Missing rename backup directory."))?;
        std::fs::create_dir_all(parent)?;
        sync_directory(&backup.dir)?;
        record.batches.push(self.batch.clone());
        let bytes = serde_json::to_vec_pretty(&record).map_err(|e| invalid(&e.to_string()))?;
        write_atomic(&path, &bytes)
    }

    pub(super) fn execute(&self, info: &Path, backup: &BackupSet, id: &str) -> Result<()> {
        self.record(backup, id)?;
        for (offset, step) in self.batch.moves[self.start..].iter().enumerate() {
            let from = info.join(&step.from);
            let to = info.join(&step.to);
            let move_file = || -> Result<()> {
                require_plain(&from)?;
                let meta = std::fs::metadata(&from)?;
                if !meta.is_file() || meta.len() != step.bytes {
                    return Err(invalid("The file changed while preparing to rename it."));
                }
                rename_guarded(&from, &to)?;
                Ok(())
            };
            if let Err(e) = move_file() {
                self.undo(info, offset)?;
                return Err(e);
            }
        }
        if let Err(e) = sync_directory(info) {
            self.rollback(info)?;
            return Err(e.into());
        }
        Ok(())
    }

    fn undo(&self, info: &Path, count: usize) -> Result<()> {
        for step in self.batch.moves[self.start..][..count].iter().rev() {
            rename_guarded(&info.join(&step.to), &info.join(&step.from))?;
        }
        sync_directory(info)?;
        Ok(())
    }

    pub(super) fn rollback(&self, info: &Path) -> Result<()> {
        self.undo(info, self.batch.moves.len() - self.start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, BackupSet, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let info = tmp.path().join("PHOTO.info");
        let backup = BackupSet {
            dir: tmp.path().join("backup"),
        };
        std::fs::create_dir(&info).unwrap();
        std::fs::create_dir(&backup.dir).unwrap();
        std::fs::write(info.join("photo.png"), b"original").unwrap();
        std::fs::write(info.join("photo_thumbnail.png"), b"thumb").unwrap();
        (tmp, backup, info)
    }

    #[test]
    fn retry_recovers_every_move_boundary_including_the_case_change_scratch_name() {
        for (new, count) in [("PHOTO", 4), ("photo_thumbnail", 2), ("edited", 2)] {
            for interrupted in 0..=count {
                let (_tmp, backup, info) = setup();
                let digest = blake3::hash(b"old metadata");
                let inspect = |resumed| {
                    Plan::inspect(&info, "photo", new, "png", digest, resumed, "PHOTO").unwrap()
                };
                let plan = inspect(None);
                plan.record(&backup, "PHOTO").unwrap();
                assert_eq!(plan.batch.moves.len(), count);
                for step in &plan.batch.moves[..interrupted] {
                    rename_guarded(&info.join(&step.from), &info.join(&step.to)).unwrap();
                }
                let partial = inventory(&info).unwrap();
                let retry = inspect(Some(&backup.dir));
                assert_eq!(retry.start, interrupted);
                retry.execute(&info, &backup, "PHOTO").unwrap();
                assert_eq!(
                    std::fs::read(info.join(format!("{new}.png"))).unwrap(),
                    b"original"
                );
                assert_eq!(
                    std::fs::read(info.join(format!("{new}_thumbnail.png"))).unwrap(),
                    b"thumb"
                );
                assert_eq!(inventory(&info).unwrap().len(), 2);
                assert_eq!(journal(&backup.dir, "PHOTO").unwrap().1.batches.len(), 1);
                retry.rollback(&info).unwrap();
                assert_eq!(inventory(&info).unwrap(), partial);
            }
        }
    }

    #[test]
    fn a_second_rename_in_the_same_backup_keeps_the_first_recovery_steps() {
        let (_tmp, backup, info) = setup();
        let first = Plan::inspect(
            &info,
            "photo",
            "second",
            "png",
            blake3::hash(b"first"),
            None,
            "PHOTO",
        )
        .unwrap();
        first.execute(&info, &backup, "PHOTO").unwrap();
        let next = Plan::inspect(
            &info,
            "second",
            "third",
            "png",
            blake3::hash(b"second"),
            Some(&backup.dir),
            "PHOTO",
        )
        .unwrap();
        next.execute(&info, &backup, "PHOTO").unwrap();
        let saved = journal(&backup.dir, "PHOTO").unwrap().1;
        assert_eq!(saved.batches.len(), 2);
        assert_eq!(saved.batches[0].moves[0].from, "photo.png");
        assert_eq!(saved.batches[1].moves[0].to, "third.png");
        next.rollback(&info).unwrap();
        first.rollback(&info).unwrap();
        assert_eq!(std::fs::read(info.join("photo.png")).unwrap(), b"original");
    }

    #[test]
    fn a_late_collision_rolls_back_the_original_and_an_unsafe_journal_is_never_executed() {
        let (_tmp, backup, info) = setup();
        let digest = blake3::hash(b"before");
        let inspect = || {
            Plan::inspect(
                &info,
                "photo",
                "next",
                "png",
                digest,
                Some(&backup.dir),
                "PHOTO",
            )
        };
        let plan = inspect().unwrap();
        std::fs::write(info.join("next_thumbnail.png"), b"unrelated").unwrap();
        assert!(plan.execute(&info, &backup, "PHOTO").is_err());
        assert_eq!(std::fs::read(info.join("photo.png")).unwrap(), b"original");
        assert_eq!(
            std::fs::read(info.join("next_thumbnail.png")).unwrap(),
            b"unrelated"
        );
        let (path, mut saved) = journal(&backup.dir, "PHOTO").unwrap();
        saved.batches[0].moves[0].from = "../elsewhere".into();
        write_atomic(&path, &serde_json::to_vec(&saved).unwrap()).unwrap();
        assert!(inspect().is_err());
        // A destination created after the last exists check still wins.
        let target = info.join("next_thumbnail.png");
        assert!(crate::exporter::rename_no_replace(&info.join("photo.png"), &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"unrelated");
        assert_eq!(std::fs::read(info.join("photo.png")).unwrap(), b"original");
    }

    #[test]
    fn rename_also_moves_companion_funscript_sidecars_and_recovers_from_interruption() {
        let tmp = tempfile::tempdir().unwrap();
        let info = tmp.path().join("VID1.info");
        let backup = BackupSet {
            dir: tmp.path().join("backup"),
        };
        std::fs::create_dir(&info).unwrap();
        std::fs::create_dir(&backup.dir).unwrap();
        std::fs::write(info.join("clip.mp4"), b"video").unwrap();
        std::fs::write(info.join("clip.funscript"), b"main-script").unwrap();
        std::fs::write(info.join("clip.roll.funscript"), b"roll-script").unwrap();

        let digest = blake3::hash(b"vid metadata");
        let plan = Plan::inspect(&info, "clip", "renamed", "mp4", digest, None, "VID1").unwrap();
        assert_eq!(plan.batch.moves.len(), 3);
        plan.record(&backup, "VID1").unwrap();
        // Simulate interruption after moving the video only.
        rename_guarded(
            &info.join(&plan.batch.moves[0].from),
            &info.join(&plan.batch.moves[0].to),
        )
        .unwrap();
        let retry = Plan::inspect(
            &info,
            "clip",
            "renamed",
            "mp4",
            digest,
            Some(&backup.dir),
            "VID1",
        )
        .unwrap();
        assert_eq!(retry.start, 1);
        retry.execute(&info, &backup, "VID1").unwrap();
        assert_eq!(std::fs::read(info.join("renamed.mp4")).unwrap(), b"video");
        assert_eq!(
            std::fs::read(info.join("renamed.funscript")).unwrap(),
            b"main-script"
        );
        assert_eq!(
            std::fs::read(info.join("renamed.roll.funscript")).unwrap(),
            b"roll-script"
        );
    }

    #[test]
    fn rename_moves_old_stem_axis_sidecar_even_when_actual_is_prefix_of_old_stem() {
        let tmp = tempfile::tempdir().unwrap();
        let info = tmp.path().join("VID2.info");
        let backup = BackupSet {
            dir: tmp.path().join("backup"),
        };
        std::fs::create_dir(&info).unwrap();
        std::fs::create_dir(&backup.dir).unwrap();
        // Actual payload on disk is `clip.mp4`, while old catalog name was `clip_v2`
        // (so `actual = "clip"` is a prefix of `old_stem = "clip_v2"`).
        std::fs::write(info.join("clip.mp4"), b"video").unwrap();
        std::fs::write(info.join("clip_v2.roll.funscript"), b"roll-script").unwrap();

        let digest = blake3::hash(b"vid2 metadata");
        let plan = Plan::inspect(&info, "clip_v2", "final", "mp4", digest, None, "VID2").unwrap();
        assert_eq!(plan.batch.moves.len(), 2);
        plan.execute(&info, &backup, "VID2").unwrap();
        assert_eq!(std::fs::read(info.join("final.mp4")).unwrap(), b"video");
        assert_eq!(
            std::fs::read(info.join("final.roll.funscript")).unwrap(),
            b"roll-script"
        );
    }
}
