//! File-level helpers of the Eagle write-back: atomic writes, the one-per-run backup set,
//! independent payload copies, thumbnails Eagle accepts, civil time.

use phoenix_core::atomic_fs::{self, WriteOptions};
use phoenix_db::layout::{require_plain, sync_directory};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::SyncError;

/// Each component below a trusted base must be a real directory or a regular file.
/// Refuse junctions too, including those that point back inside the library.
pub fn plain_child(base: &Path, rel: &Path) -> Result<PathBuf, SyncError> {
    require_plain(base)?;
    let mut path = base.to_path_buf();
    for component in rel.components() {
        let std::path::Component::Normal(part) = component else {
            return Err(SyncError::Invalid("Invalid relative library path".into()));
        };
        path.push(part);
        require_plain(&path)?;
    }
    Ok(path)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SyncError> {
    replace_file(path, bytes)?;
    sync_directory(path.parent().expect("checked by replace_file"))?;
    Ok(())
}

/// Returns an error only before the publication point. The caller is
/// responsible for the directory flush after a successful rename.
pub(super) fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), SyncError> {
    let dir = path
        .parent()
        .ok_or_else(|| SyncError::Io("Missing parent directory".into()))?;
    require_plain(dir)?;
    require_plain(path)?;
    atomic_fs::replace_with(path, WriteOptions::FILE_SYNCED, |file| {
        file.write_all(bytes)
    })?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct BackupSet {
    pub dir: PathBuf,
}

impl BackupSet {
    pub fn save(&self, root: &Path, rel: &Path) -> Result<(), SyncError> {
        let src = plain_child(root, rel)?;
        let dst = plain_child(&self.dir, &Path::new("library").join(rel))?;
        if dst.is_file() {
            return Ok(());
        }
        if !src.is_file() {
            return Err(SyncError::Io(format!("Cannot back up {}", src.display())));
        }
        let parent = dst
            .parent()
            .ok_or_else(|| SyncError::Io("Missing backup path".into()))?;
        std::fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        let mut input = std::fs::File::open(&src)?;
        let len = input.metadata()?.len();
        if std::io::copy(&mut input, &mut tmp)? != len {
            return Err(SyncError::Io(format!(
                "Incomplete backup of {}",
                src.display()
            )));
        }
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(&dst).map_err(|e| e.error)?;
        sync_directory(parent)?;
        Ok(())
    }
}

/// Keep the exported original independent of future edits in either app.
pub fn copy_asset(src: &Path, dst: &Path) -> Result<(), SyncError> {
    require_plain(src)?;
    let mut input = std::fs::File::open(src)?;
    let mut output = std::fs::File::create_new(dst)?;
    let len = input.metadata()?.len();
    if std::io::copy(&mut input, &mut output)? != len {
        return Err(SyncError::Io(format!(
            "Incomplete original: {}",
            src.display()
        )));
    }
    output.sync_all()?;
    Ok(())
}

pub fn thumbnail_png(src: &Path) -> Option<Vec<u8>> {
    let img = image::ImageReader::open(src)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// `YYYYMMDD-HHMMSS` (UTC) of a millisecond Unix time, for backup-set names.
pub fn civil_stamp(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's days → civil date.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_stamp_matches_known_instants() {
        assert_eq!(civil_stamp(0), "19700101-000000");
        assert_eq!(civil_stamp(1_795_979_626_638), "20261129-191346");
        assert_eq!(civil_stamp(951_782_400_000), "20000229-000000");
    }

    #[test]
    fn atomic_writes_leave_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        write_atomic(&path, b"{}").unwrap();
        write_atomic(&path, b"[1]").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"[1]");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
