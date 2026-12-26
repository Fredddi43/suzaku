//! An AppImage mounts a read-only filesystem. Replace the outer image on its own volume.
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::feed::Package;

const CHANGED: &str = "The original AppImage has changed. Restart Suzaku and check again.";
const DISK: &str = "Cannot replace the AppImage. Check that its folder is writable.";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Image {
    path: PathBuf,
    device: u64,
    inode: u64,
    size: u64,
    modified: std::time::SystemTime,
}

impl Image {
    pub(super) fn current(exe: &Path) -> Result<Option<Self>, &'static str> {
        Self::detect(
            exe,
            std::env::var_os("APPDIR").map(PathBuf::from),
            std::env::var_os("APPIMAGE").map(PathBuf::from),
        )
    }

    fn detect(
        exe: &Path,
        mount: Option<PathBuf>,
        path: Option<PathBuf>,
    ) -> Result<Option<Self>, &'static str> {
        let Some(mount) = mount else { return Ok(None) };
        // APPDIR and APPIMAGE can be inherited from a completely unrelated parent application.
        if !mount.is_absolute() || exe != mount.join("usr/bin/suzaku") {
            return Ok(None);
        }
        let path = path.ok_or(CHANGED)?;
        Self::inspect(&path).map(Some)
    }

    fn inspect(path: &Path) -> Result<Self, &'static str> {
        let metadata = path.symlink_metadata().map_err(|_| CHANGED)?;
        if !path.is_absolute() || !metadata.is_file() || metadata.mode() & 0o111 == 0 {
            return Err(CHANGED);
        }
        let mut header = [0; 11];
        File::open(path)
            .and_then(|mut f| f.read_exact(&mut header))
            .map_err(|_| CHANGED)?;
        if &header[..4] != b"\x7fELF" || &header[8..] != b"AI\x02" {
            return Err(CHANGED);
        }
        Ok(Self {
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: metadata.modified().map_err(|_| CHANGED)?,
        })
    }

    pub(super) fn parent(&self) -> Result<&Path, &'static str> {
        self.path.parent().ok_or(DISK)
    }

    pub(super) fn install(&self, download: &Path, package: &Package) -> Result<(), &'static str> {
        let mut staged = tempfile::NamedTempFile::new_in(self.parent()?).map_err(|_| DISK)?;
        let mut source = File::open(download)
            .map_err(|_| DISK)?
            .take(package.size + 1);
        io::copy(&mut source, &mut staged).map_err(|_| DISK)?;
        package.verify_file(staged.path())?;
        let mode = self.path.symlink_metadata().map_err(|_| CHANGED)?.mode() & 0o777;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|_| DISK)?;
        staged.as_file().sync_all().map_err(|_| DISK)?;
        Self::inspect(staged.path())?;
        if Self::inspect(&self.path)? != *self {
            return Err(CHANGED);
        }
        staged.persist(&self.path).map_err(|_| DISK)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &[u8] = b"\x7fELF\x02\x01\x01\x00AI\x02old";
    const NEW: &[u8] = b"\x7fELF\x02\x01\x01\x00AI\x02new";

    fn image(dir: &Path) -> PathBuf {
        let path = dir.join("My Suzaku.AppImage");
        fs::write(&path, OLD).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).unwrap();
        path
    }

    #[test]
    fn inherited_environment_links_and_unrelated_programs_are_not_images() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("mount");
        let exe = mount.join("usr/bin/suzaku");
        let path = image(dir.path());
        assert!(
            Image::detect(&exe, Some(mount.clone()), Some(path.clone()))
                .unwrap()
                .is_some()
        );
        assert!(
            Image::detect(
                Path::new("/home/me/bin/suzaku"),
                Some(mount),
                Some(path.clone())
            )
            .unwrap()
            .is_none()
        );
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        assert!(Image::inspect(&alias).is_err());
        fs::write(&path, b"ordinary executable").unwrap();
        assert!(Image::inspect(&path).is_err());
    }

    #[test]
    fn only_replace_the_same_image_with_a_verified_executable() {
        let dir = tempfile::tempdir().unwrap();
        let path = image(dir.path());
        let target = Image::inspect(&path).unwrap();
        let package = Package {
            size: NEW.len() as u64,
            sha256: phoenix_core::plugin_store::sha256_hex(NEW),
        };
        let update = dir.path().join("update");
        fs::write(&update, OLD).unwrap();
        assert!(target.install(&update, &package).is_err());
        assert_eq!(fs::read(&path).unwrap(), OLD);
        fs::write(&update, NEW).unwrap();
        target.install(&update, &package).unwrap();
        assert_eq!(fs::read(&path).unwrap(), NEW);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o750);
        assert!(target.install(&update, &package).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
