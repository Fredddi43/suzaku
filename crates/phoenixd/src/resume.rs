//! A transfer has one opaque UUID, one total length and one append-only prefix.
//! The prefix survives disconnects and daemon restarts for up to a day of inactivity.
use super::*;
use std::sync::{LazyLock, Mutex};

static ACTIVE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

pub(super) struct Range {
    key: String,
    total: u64,
    bounds: Option<(u64, u64)>,
}
impl Drop for Range {
    fn drop(&mut self) {
        ACTIVE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

/// The marker that exists while a finished prefix is also linked into the library as the stored
/// original (see `persist_upload`): between the link and the unlinking of the staging name a
/// kill would leave the two names sharing one file, and resuming the transfer would truncate the
/// stored original. A prefix with a marker (or, where the platform can tell, a second link) is
/// never resumed.
pub(super) fn link_marker(part: &FsPath) -> std::path::PathBuf {
    let mut name = part.as_os_str().to_owned();
    name.push(".linked");
    name.into()
}

/// Whether the file has another name (a hard link) besides this one.
fn shared_with_another_name(path: &FsPath) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        path.symlink_metadata().is_ok_and(|m| m.nlink() > 1)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

pub fn sweep(dir: &FsPath) {
    let Ok(files) = dir.read_dir() else { return };
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    for file in files.flatten() {
        let name = file.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("resume-")
            && let Some(part) = name.strip_suffix(".linked")
            && !active.contains(part)
            && !dir.join(part).exists()
        {
            // A marker whose staging name is gone has done its job.
            let _ = std::fs::remove_file(file.path());
            continue;
        }
        if !name.starts_with("resume-")
            || !name.ends_with(".part")
            || active.contains(name.as_ref())
        {
            continue;
        }
        if file.file_type().is_ok_and(|t| t.is_file())
            && file
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() > 86400)
        {
            let _ = std::fs::remove_file(file.path());
        }
    }
}

impl Range {
    pub fn parse(
        headers: &axum::http::HeaderMap,
        length: Option<u64>,
    ) -> Result<Option<Self>, ApiError> {
        let Some(raw) = headers.get(header::CONTENT_RANGE) else {
            return Ok(None);
        };
        let invalid = || ApiError::bad_request("Invalid upload range");
        let id = headers
            .get("x-suzaku-transfer")
            .and_then(|v| v.to_str().ok())
            .filter(|id| id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(invalid)?;
        let (part, total) = raw
            .to_str()
            .ok()
            .and_then(|r| r.strip_prefix("bytes "))
            .and_then(|r| r.split_once('/'))
            .ok_or_else(invalid)?;
        let total = total
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        check_capacity(total, u64::MAX)?;
        let bounds = if part == "*" {
            if length.unwrap_or_default() != 0 {
                return Err(invalid());
            }
            None
        } else {
            let (start, end) = part.split_once('-').ok_or_else(invalid)?;
            let start = start.parse::<u64>().map_err(|_| invalid())?;
            let end = end.parse::<u64>().map_err(|_| invalid())?;
            if end >= total || end < start || length != Some(end - start + 1) {
                return Err(invalid());
            }
            Some((start, end))
        };
        let key = format!("resume-{}-{total}.part", id.to_ascii_lowercase());
        if !ACTIVE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone())
        {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Upload in progress",
            ));
        }
        Ok(Some(Self { key, total, bounds }))
    }

    pub fn open(&self, dir: &FsPath) -> Result<Stage, ApiError> {
        let path = dir.join(&self.key);
        let marker = link_marker(&path);
        if (marker.exists() || shared_with_another_name(&path)) && path.symlink_metadata().is_ok() {
            // A finished upload whose commit was cut short: the staging name may be the stored
            // original itself. Drop the name (never write through it) and start over.
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(&marker);
        }
        let offset = match path.symlink_metadata() {
            Ok(m) if m.is_file() && m.len() <= self.total => m.len().min(self.total - 1),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            _ => return Err(ApiError::forbidden("Invalid transfer file")),
        };
        let Some((start, end)) = self.bounds else {
            return Ok(Stage::Probe(offset));
        };
        if start != offset {
            return Err(ApiError::new(StatusCode::CONFLICT, "Upload offset changed"));
        }
        let reservation = Reservation::acquire(dir, self.total - offset)?;
        // Not `append(true)`: on Windows an append-only handle lacks FILE_WRITE_DATA, so
        // `set_len` (SetEndOfFile) would fail on every resumed chunk. Truncate to the agreed
        // prefix and write from there.
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(storage_error)?;
        file.set_len(offset).map_err(storage_error)?;
        std::io::Seek::seek(&mut file, std::io::SeekFrom::End(0)).map_err(storage_error)?;
        // The prefix belongs to the transfer, not to this request: a client that disconnects
        // while the file is being opened, or fails mid-chunk, must not delete it. The handler
        // turns cleanup back on only once the whole file is staged.
        let mut temp = tempfile::TempPath::try_from_path(path).map_err(storage_error)?;
        temp.disable_cleanup(true);
        Ok(Stage::Write(
            file,
            temp,
            reservation,
            offset,
            end + 1 == self.total,
        ))
    }
}

pub(super) enum Stage {
    Probe(u64),
    Write(std::fs::File, tempfile::TempPath, Reservation, u64, bool),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranged(dir: &FsPath, id: &str, range: &str) -> Range {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::CONTENT_RANGE, range.parse().unwrap());
        headers.insert("x-suzaku-transfer", id.parse().unwrap());
        let length = range
            .split_once(' ')
            .and_then(|(_, r)| r.split_once('/'))
            .and_then(|(part, _)| part.split_once('-'))
            .map(|(a, b)| b.parse::<u64>().unwrap() - a.parse::<u64>().unwrap() + 1);
        let _ = dir;
        Range::parse(&headers, length).unwrap().unwrap()
    }

    #[test]
    fn a_prefix_that_is_also_the_stored_original_is_never_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let stored = dir.path().join("stored-original.bin");
        std::fs::write(&stored, b"abcdef").unwrap();
        // Killed between linking the finished upload into the library and unlinking the
        // staging name: the marker says so ...
        let range = ranged(
            dir.path(),
            "11223344556677881122334455667788",
            "bytes 5-5/6",
        );
        let part = dir.path().join(&range.key);
        std::fs::hard_link(&stored, &part).unwrap();
        std::fs::write(link_marker(&part), b"").unwrap();
        // ... and the client's retry (the last byte again) must not truncate the original.
        let result = range.open(dir.path());
        assert!(matches!(result, Err(ref e) if e.status == StatusCode::CONFLICT));
        assert_eq!(std::fs::read(&stored).unwrap(), b"abcdef");
        assert!(!part.exists(), "the staging name is dropped");
        assert!(!link_marker(&part).exists());
        drop(range);
        // The same on Unix without a marker: a second link alone is reason enough.
        #[cfg(unix)]
        {
            let range = ranged(
                dir.path(),
                "99887766554433229988776655443322",
                "bytes 5-5/6",
            );
            let part = dir.path().join(&range.key);
            std::fs::hard_link(&stored, &part).unwrap();
            assert!(
                matches!(range.open(dir.path()), Err(ref e) if e.status == StatusCode::CONFLICT)
            );
            assert_eq!(std::fs::read(&stored).unwrap(), b"abcdef");
            assert!(!part.exists());
        }
    }

    #[test]
    fn an_unshared_prefix_still_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let range = ranged(
            dir.path(),
            "aabbccddeeff00112233445566778899",
            "bytes 5-5/6",
        );
        let part = dir.path().join(&range.key);
        std::fs::write(&part, b"abcdef").unwrap();
        assert!(matches!(range.open(dir.path()), Ok(Stage::Write(..))));
    }

    #[test]
    fn opening_for_write_keeps_the_file_when_the_stage_is_dropped() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::CONTENT_RANGE, "bytes 3-5/6".parse().unwrap());
        headers.insert(
            "x-suzaku-transfer",
            "00112233445566778899aabbccddeeff".parse().unwrap(),
        );
        let range = Range::parse(&headers, Some(3)).unwrap().unwrap();
        let path = dir.path().join(&range.key);
        std::fs::write(&path, b"abc").unwrap();
        let Ok(Stage::Write(mut file, temp, _reservation, offset, last)) = range.open(dir.path())
        else {
            panic!("open for write");
        };
        assert_eq!((offset, last), (3, true));
        file.write_all(b"def").unwrap();
        drop((file, temp));
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdef");
        // A complete file resumes from its last byte: the open cuts the file back to it.
        drop(range);
        headers.insert(header::CONTENT_RANGE, "bytes 5-5/6".parse().unwrap());
        let range = Range::parse(&headers, Some(1)).unwrap().unwrap();
        let Ok(Stage::Write(file, temp, _reservation, offset, last)) = range.open(dir.path())
        else {
            panic!("open for write");
        };
        assert_eq!((offset, last), (5, true));
        drop((file, temp));
        assert_eq!(std::fs::read(&path).unwrap(), b"abcde");
    }
}
