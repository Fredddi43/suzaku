//! Crash-safe file replacement shared by every crate: write a uniquely named sibling temp file,
//! then rename it over the destination, so a reader sees either the old or the new contents,
//! never a torn file.
//!
//! What a caller can choose ([`WriteOptions`]):
//! - **Durability.** [`Durability::Cache`] skips every fsync (thumbnails, caches: losing the
//!   newest copy after a power cut only costs a regeneration). [`Durability::FileSynced`] flushes
//!   the file before the rename, so the rename never publishes unwritten blocks.
//!   [`Durability::Durable`] also flushes the parent directory after the rename, so the new
//!   name itself survives a crash (settings, credentials, allowlists).
//! - **Private permissions.** [`WriteOptions::private`] creates the temp file with mode `0600` on
//!   Unix, before any byte is written, so a secret is never readable by others even briefly.
//! - **Missing parents.** [`WriteOptions::create_parent`] creates missing parent directories.
//!   It is opt-in: a library on a removable drive must fail rather than recreate its directory
//!   on the empty mount point.
//!
//! Every temp file is created exclusively (`O_CREAT | O_EXCL`): a pre-existing file or symlink at
//! the temp path (planted, or left by a crash) is never opened, truncated or followed, so it
//! cannot keep weaker permissions or redirect the write. Temp names start with `.` and end with
//! `.tmp` (`.<name>.<pid>.<seq>.<nanos>.tmp`), so directory scans can skip them. A failure
//! before the rename removes the temp file and leaves the previous file untouched.
//!
//! Policies that differ per caller (refusing symlinked destinations or parents, reporting a
//! failed directory sync as a soft warning) stay with the caller: [`replace_with`] stops at the
//! rename, and [`sync_directory`] is public.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// How hard a write tries to survive a crash or power loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// No fsync. The rename is still atomic for readers, but a crash may lose the new contents.
    Cache,
    /// fsync the file before the rename.
    FileSynced,
    /// fsync the file before the rename and the parent directory after it.
    Durable,
}

/// Options for [`write`], [`write_with`] and [`replace_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteOptions {
    pub durability: Durability,
    /// Create the file with mode `0600` (Unix only; ignored elsewhere).
    pub private: bool,
    /// Create missing parent directories first.
    pub create_parent: bool,
}

impl WriteOptions {
    /// No fsync, default permissions.
    pub const CACHE: Self = Self::new(Durability::Cache);
    /// File fsync before the rename, default permissions.
    pub const FILE_SYNCED: Self = Self::new(Durability::FileSynced);
    /// File and directory fsync, default permissions.
    pub const DURABLE: Self = Self::new(Durability::Durable);

    pub const fn new(durability: Durability) -> Self {
        Self {
            durability,
            private: false,
            create_parent: false,
        }
    }

    /// The same options, creating the file readable and writable by its owner only.
    pub const fn private(self) -> Self {
        Self {
            private: true,
            ..self
        }
    }

    /// The same options, creating missing parent directories first.
    pub const fn create_parent(self) -> Self {
        Self {
            create_parent: true,
            ..self
        }
    }
}

/// Atomically replaces `path` with `bytes`.
pub fn write(path: &Path, bytes: &[u8], options: WriteOptions) -> io::Result<()> {
    write_with(path, options, |file| file.write_all(bytes))
}

/// Like [`write`], with the contents produced by `fill` writing into the temp file. An error from
/// `fill` aborts the write and removes the temp file.
pub fn write_with(
    path: &Path,
    options: WriteOptions,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    replace_with(path, options, fill)?;
    if options.durability == Durability::Durable {
        sync_directory(parent_dir(path))?;
    }
    Ok(())
}

/// Everything [`write_with`] does up to and including the rename, which is the commit point,
/// but never syncs the directory (even for [`Durability::Durable`]): the caller decides what a
/// failed [`sync_directory`] means once the new file is already in place.
pub fn replace_with(
    path: &Path,
    options: WriteOptions,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    if options.create_parent {
        fs::create_dir_all(parent_dir(path))?;
    }
    let (tmp, mut file) = create_temp(path, options.private)?;
    let result = (|| {
        fill(&mut file)?;
        if options.durability != Durability::Cache {
            file.sync_all()?;
        }
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Flushes `dir`'s entries so a rename into it survives a crash. Filesystems that cannot sync a
/// directory (`Unsupported`/`InvalidInput`) count as synced; Windows' standard file API cannot
/// open a directory for flushing, so it is a no-op there.
pub fn sync_directory(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Err(err) = File::open(dir)?.sync_all()
        && !matches!(
            err.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
        )
    {
        return Err(err);
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Whether `name` looks like a temp file written by this module.
pub fn is_temp_name(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

/// Streams `path` and returns its lowercase hex SHA-256 digest.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Exclusively creates a fresh temp sibling of `path`, retrying on a name collision.
fn create_temp(path: &Path, private: bool) -> io::Result<(PathBuf, File)> {
    let mut attempts = 0;
    loop {
        let tmp = temp_sibling(path);
        match open_exclusive(&tmp, private) {
            Ok(file) => return Ok((tmp, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && attempts < 16 => {
                attempts += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// `O_CREAT | O_EXCL`: fails on any existing entry, including a symlink (never followed).
fn open_exclusive(tmp: &Path, private: bool) -> io::Result<File> {
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    open.open(tmp)
}

fn temp_sibling(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    parent_dir(path).join(format!(".{name}.{}.{seq}.{nanos}.tmp", std::process::id()))
}

/// Name of the per-library data folder inside a portable/adopted library.
pub const DATA_DIR_NAME: &str = "suzaku";

/// Reject symbolic links and Windows junctions at managed file and directory boundaries.
/// A missing component is fine when the caller is about to create it.
pub fn require_plain(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    #[cfg(windows)]
    let link = {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    };
    #[cfg(not(windows))]
    let link = meta.is_symlink();
    if link {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Refusing a linked library path: {}", path.display()),
        ));
    }
    Ok(())
}

/// A single path component that cannot traverse: non-empty, no separators, no NUL, not `.`/`..`,
/// and exactly one normal component (so a Windows drive-relative `C:foo` is rejected too).
pub fn is_plain_file_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(part)), None) if part == std::ffi::OsStr::new(name)
    )
}

/// Resolves `path` by canonicalizing its deepest existing ancestor and re-attaching the
/// remaining (not-yet-created) trailing components, collapsing `.` and `..`. Prevents a
/// symlinked ancestor from hiding containment when `path` or its parent does not yet exist.
pub fn canonicalize_deepest_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut suffix: Vec<std::path::Component<'_>> = Vec::new();
    let mut cursor = path;
    loop {
        let Some(last) = cursor.components().next_back() else {
            return path.to_path_buf();
        };
        let Some(parent) = cursor.parent() else {
            return path.to_path_buf();
        };
        if parent == cursor {
            return path.to_path_buf();
        }
        suffix.push(last);
        cursor = parent;
        if let Ok(mut canon) = fs::canonicalize(cursor) {
            for comp in suffix.into_iter().rev() {
                match comp {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        canon.pop();
                    }
                    other => canon.push(other.as_os_str()),
                }
            }
            return canon;
        }
    }
}

/// Whether `uploads` may be written to or removed from, given the adopted library: not when it
/// lies inside the Eagle library, except inside the library's own `suzaku/` folder.
pub fn uploads_allowed(uploads: &Path, library_root: Option<&Path>) -> bool {
    let Some(root) = library_root.and_then(|r| fs::canonicalize(r).ok()) else {
        return true;
    };
    let uploads = canonicalize_deepest_ancestor(uploads);
    !uploads.starts_with(&root) || uploads.starts_with(root.join(DATA_DIR_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "phoenix-atomic-fs-{tag}-{}-{}",
                std::process::id(),
                COUNTER_FOR_TESTS.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    static COUNTER_FOR_TESTS: AtomicU64 = AtomicU64::new(0);

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn writes_and_replaces_without_leaving_temp_files() {
        for options in [
            WriteOptions::CACHE,
            WriteOptions::FILE_SYNCED,
            WriteOptions::DURABLE,
        ] {
            let dir = TempDir::new("replace");
            let path = dir.0.join("settings.json");
            write(&path, b"one", options).unwrap();
            write(&path, b"two", options).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"two");
            assert_eq!(names(&dir.0), vec!["settings.json"]);
        }
    }

    #[test]
    fn creates_missing_parent_directories_only_when_asked() {
        let dir = TempDir::new("parents");
        let path = dir.0.join("a/b/c.json");
        let err = write(&path, b"{}", WriteOptions::DURABLE).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!dir.0.join("a").exists());
        write(&path, b"{}", WriteOptions::DURABLE.create_parent()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{}");
    }

    #[test]
    fn failed_fill_keeps_the_old_file_and_removes_the_temp() {
        let dir = TempDir::new("fail");
        let path = dir.0.join("data.bin");
        write(&path, b"old", WriteOptions::DURABLE).unwrap();
        let err = write_with(&path, WriteOptions::DURABLE, |file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("boom"))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "boom");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(names(&dir.0), vec!["data.bin"]);
    }

    #[test]
    fn temp_names_are_unique_hidden_and_recognised() {
        let path = Path::new("/x/y/state.json");
        let a = temp_sibling(path);
        let b = temp_sibling(path);
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(Path::new("/x/y")));
        let name = a.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".state.json."), "{name}");
        assert!(is_temp_name(name));
        assert!(!is_temp_name("state.json"));
    }

    #[test]
    fn relative_bare_file_names_write_into_the_current_directory_parent() {
        assert_eq!(parent_dir(Path::new("file.json")), Path::new("."));
        assert_eq!(
            temp_sibling(Path::new("file.json")).parent(),
            Some(Path::new("."))
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_owner_only_even_over_a_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("private");
        let path = dir.0.join("credentials.json");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write(&path, b"secret", WriteOptions::DURABLE.private()).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(fs::read(&path).unwrap(), b"secret");
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_at_a_temp_path_is_never_followed() {
        let dir = TempDir::new("symlink");
        let target = dir.0.join("target");
        fs::write(&target, b"untouched").unwrap();
        let planted = temp_sibling(&dir.0.join("out.json"));
        std::os::unix::fs::symlink(&target, &planted).unwrap();
        let err = open_exclusive(&planted, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        // A real write picks a fresh name and leaves the symlink's target alone.
        write(&dir.0.join("out.json"), b"new", WriteOptions::DURABLE).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        assert_eq!(fs::read(dir.0.join("out.json")).unwrap(), b"new");
    }

    #[test]
    fn sync_directory_accepts_an_existing_directory() {
        let dir = TempDir::new("sync");
        sync_directory(&dir.0).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn uploads_allowed_blocks_symlinked_ancestor_even_when_data_dir_is_missing() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("uploads-ancestor");
        let eagle_root = dir.0.join("adopted.library");
        fs::create_dir_all(&eagle_root).unwrap();

        let alias = dir.0.join("alias_to_eagle");
        symlink(&eagle_root, &alias).unwrap();

        // Neither `nested` nor `uploads` exists yet, but `alias` points at `eagle_root`.
        let nested_uploads = alias.join("nested").join("uploads");
        assert!(
            !uploads_allowed(&nested_uploads, Some(&eagle_root)),
            "symlinked ancestor pointing into adopted Eagle library must be rejected"
        );

        // Inside `<eagle_root>/suzaku/` remains allowed even before creation.
        let suzaku_uploads = alias.join(DATA_DIR_NAME).join("uploads");
        assert!(uploads_allowed(&suzaku_uploads, Some(&eagle_root)));
    }
}
