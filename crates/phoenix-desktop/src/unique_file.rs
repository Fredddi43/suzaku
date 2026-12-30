//! Shared collision-safe unique filename generation and durable file creation helpers.
//!
//! Unifies numbered-suffix collision retry (`file_name`, `stem (2).ext`, …, `stem (10000).ext`),
//! `sync_all` durability, Windows-safe partial-file cleanup, and consistent
//! `io::ErrorKind::AlreadyExists` exhaustion across board export, edited image export, and
//! library transfer.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Maximum number of numbered filename candidates (`name`, `stem (2).ext`, …, `stem (10000).ext`)
/// tried before failing with [`io::ErrorKind::AlreadyExists`].
pub const MAX_UNIQUE_ATTEMPTS: u32 = 10_000;

/// Splits `file_name` on the last `.` so `photo.jpg` becomes `("photo", Some("jpg"))`,
/// `.board.png.part` becomes `(".board.png", Some("part"))`, while leading-dot dotfiles without
/// a second dot (`.env`) and extensionless names (`README`) become `(file_name, None)`.
#[inline]
fn split_stem_ext(file_name: &str) -> (&str, Option<&str>) {
    match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, Some(ext)),
        _ => (file_name, None),
    }
}

/// Formats the `attempt`-th candidate (`attempt == 0` is `file_name`, `attempt == 1` is
/// `stem (2).ext`, …, up to `stem (10000).ext`).
#[inline]
fn candidate_file_name(file_name: &str, stem: &str, ext: Option<&str>, attempt: u32) -> String {
    if attempt == 0 {
        file_name.to_string()
    } else if let Some(ext) = ext {
        format!("{stem} ({}).{ext}", attempt + 1)
    } else {
        format!("{stem} ({})", attempt + 1)
    }
}

/// Tries up to [`MAX_UNIQUE_ATTEMPTS`] candidate paths in `dir` (`file_name`, then
/// `stem (2).ext` through `stem (10000).ext`), retrying whenever `try_candidate` returns an
/// [`io::ErrorKind::AlreadyExists`] error. Returns [`io::ErrorKind::AlreadyExists`] when all
/// candidates are taken.
pub fn try_unique_path<T>(
    dir: &Path,
    file_name: &str,
    mut try_candidate: impl FnMut(&Path) -> io::Result<T>,
) -> io::Result<T> {
    let (stem, ext) = split_stem_ext(file_name);
    for attempt in 0..MAX_UNIQUE_ATTEMPTS {
        let candidate_name = candidate_file_name(file_name, stem, ext, attempt);
        let path = dir.join(&candidate_name);
        match try_candidate(&path) {
            Ok(value) => return Ok(value),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many files with the same name",
    ))
}

/// Atomically creates and writes `bytes` to `dir/file_name`, or `dir/stem (2).ext`, …,
/// `dir/stem (10000).ext` via `create_new(true)`. Calls `sync_all()` before returning and drops
/// the file handle before removing any partial file on write/sync failure.
pub fn write_unique(dir: &Path, file_name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    write_unique_with(dir, file_name, |file| {
        file.write_all(bytes)?;
        file.sync_all()
    })
}

fn write_unique_with(
    dir: &Path,
    file_name: &str,
    mut write_and_sync: impl FnMut(&mut fs::File) -> io::Result<()>,
) -> io::Result<PathBuf> {
    try_unique_path(dir, file_name, |candidate| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(candidate)?;
        if let Err(err) = write_and_sync(&mut file) {
            // Drop the open handle before removing the partial file so Windows cleanup succeeds.
            drop(file);
            let _ = fs::remove_file(candidate);
            return Err(err);
        }
        Ok(candidate.to_path_buf())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_unique_uses_free_name_and_increments_on_collision() {
        let dir = tempfile::tempdir().expect("tempdir");

        let p1 = write_unique(dir.path(), "board.png", b"first").expect("write 1");
        assert_eq!(p1, dir.path().join("board.png"));
        assert_eq!(fs::read(&p1).unwrap(), b"first");

        let p2 = write_unique(dir.path(), "board.png", b"second").expect("write 2");
        assert_eq!(p2, dir.path().join("board (2).png"));
        assert_eq!(fs::read(&p2).unwrap(), b"second");

        let p3 = write_unique(dir.path(), "board.png", b"third").expect("write 3");
        assert_eq!(p3, dir.path().join("board (3).png"));
        assert_eq!(fs::read(&p3).unwrap(), b"third");
    }

    #[test]
    fn write_unique_preserves_dotfiles_and_extensionless_names() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Leading-dot dotfile without a second dot keeps full name as stem.
        let d1 = write_unique(dir.path(), ".env", b"1").expect("dotfile 1");
        let d2 = write_unique(dir.path(), ".env", b"2").expect("dotfile 2");
        assert_eq!(d1, dir.path().join(".env"));
        assert_eq!(d2, dir.path().join(".env (2)"));

        // Leading-dot staged part file splits on the last dot.
        let s1 = write_unique(dir.path(), ".board.png.part", b"1").expect("part 1");
        let s2 = write_unique(dir.path(), ".board.png.part", b"2").expect("part 2");
        assert_eq!(s1, dir.path().join(".board.png.part"));
        assert_eq!(s2, dir.path().join(".board.png (2).part"));

        // Extensionless name appends ` (2)`.
        let e1 = write_unique(dir.path(), "README", b"1").expect("extless 1");
        let e2 = write_unique(dir.path(), "README", b"2").expect("extless 2");
        assert_eq!(e1, dir.path().join("README"));
        assert_eq!(e2, dir.path().join("README (2)"));
    }

    #[test]
    fn try_unique_path_attempts_10000_candidates_and_returns_already_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut seen = Vec::new();
        let err = try_unique_path::<PathBuf>(dir.path(), "shot.png", |candidate| {
            let name = candidate
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap()
                .to_string();
            seen.push(name);
            Err(io::Error::new(io::ErrorKind::AlreadyExists, "taken"))
        })
        .expect_err("exhaustion must fail");

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(seen.len(), MAX_UNIQUE_ATTEMPTS as usize);
        assert_eq!(seen.first().map(String::as_str), Some("shot.png"));
        assert_eq!(seen.get(1).map(String::as_str), Some("shot (2).png"));
        assert_eq!(seen.last().map(String::as_str), Some("shot (10000).png"));
    }

    #[test]
    fn write_unique_cleans_up_partial_file_on_write_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = write_unique_with(dir.path(), "broken.png", |file| {
            file.write_all(b"partial")?;
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "simulated failure",
            ))
        })
        .expect_err("simulated write failure must return Err");

        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        assert!(
            !dir.path().join("broken.png").exists(),
            "partial file must be removed after dropping handle"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn write_unique_propagates_non_collision_errors_without_retrying() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_dir = dir.path().join("does-not-exist");
        let err = write_unique(&missing_dir, "out.png", b"data").expect_err("missing dir");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
