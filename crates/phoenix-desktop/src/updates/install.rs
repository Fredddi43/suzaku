//! Install only during final shutdown. Never unpack an archive over a library.
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;

use super::feed::version;
use super::feed::{Manifest, Package};

const INVALID: &str = "The update package does not match this installation.";
const DISK: &str =
    "Cannot update this installation. Check permissions or use the release download.";
#[cfg(windows)]
const BINARIES: [&str; 3] = ["suzakud.exe", "suzaku-cli.exe", "suzaku.exe"];
#[cfg(not(windows))]
const BINARIES: [&str; 3] = ["suzakud", "suzaku-cli", "suzaku"];

#[cfg(target_os = "linux")]
const MEDIA_FILES: &[&str] = &["suzaku-ffmpeg", "suzaku-ffprobe", "suzaku-ffmpeg.LICENSE"];
#[cfg(not(target_os = "linux"))]
const MEDIA_FILES: &[&str] = &[];

const MSI: &str = "suzaku-windows-x86_64.msi";

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Portable(PathBuf),
    #[cfg(target_os = "linux")]
    AppImage(super::appimage::Image),
    #[cfg(target_os = "macos")]
    App(PathBuf),
    #[cfg(windows)]
    Msi {
        per_user: bool,
        default_updates: bool,
    },
}

impl Target {
    fn current() -> Result<Self, &'static str> {
        let exe = std::env::current_exe().map_err(|_| DISK)?;
        let folder = exe.parent().ok_or(INVALID)?;
        if !exe.ends_with(BINARIES[2]) {
            return Err(INVALID);
        }
        #[cfg(any(target_os = "linux", windows))]
        if super::managed_program(&exe) {
            return Err(INVALID);
        }
        #[cfg(target_os = "linux")]
        if let Some(image) = super::appimage::Image::current(&exe)? {
            return Ok(Self::AppImage(image));
        }
        #[cfg(windows)]
        for (root, per_user) in [
            (windows_registry::LOCAL_MACHINE, false),
            (windows_registry::CURRENT_USER, true),
        ] {
            if let Ok(key) = root.open(r"Software\Suzaku")
                && let Ok(path) = key.get_string("DesktopInstallDir")
                && let Ok(installed) = fs::canonicalize(path.trim_end_matches('\0'))
                && fs::canonicalize(folder).is_ok_and(|p| p == installed)
            {
                return Ok(Self::Msi {
                    per_user,
                    default_updates: !matches!(key.get_u32("DefaultAutomaticUpdates"), Ok(0)),
                });
            }
        }
        #[cfg(target_os = "macos")]
        if folder.ends_with("Contents/MacOS") {
            let app = folder.ancestors().nth(2).ok_or(INVALID)?;
            if app.extension().is_none_or(|ext| ext != "app") || app.starts_with("/Volumes") {
                return Err("Move Suzaku to Applications before installing updates.");
            }
            return Ok(Self::App(app.to_owned()));
        }
        Ok(Self::Portable(folder.to_owned()))
    }

    fn asset(&self, _manifest: &Manifest) -> String {
        match self {
            #[cfg(target_os = "linux")]
            Self::AppImage(_) => format!("suzaku-linux-{}.AppImage", std::env::consts::ARCH),
            #[cfg(windows)]
            Self::Msi { .. } => MSI.into(),
            #[cfg(windows)]
            Self::Portable(_) => "suzaku-windows-x86_64.zip".into(),
            #[cfg(target_os = "macos")]
            Self::App(_) => {
                let signed = format!("Suzaku-{}-macos-arm64.dmg", _manifest.version);
                if _manifest.packages.contains_key(&signed) {
                    signed
                } else {
                    format!("Suzaku-{}-macos-arm64-unnotarized.dmg", _manifest.version)
                }
            }
            #[cfg(target_os = "macos")]
            Self::Portable(_) => "suzaku-macos-aarch64.tar.gz".into(),
            #[cfg(all(not(any(windows, target_os = "macos")), target_arch = "aarch64"))]
            Self::Portable(_) => "suzaku-linux-aarch64.tar.gz".into(),
            #[cfg(not(any(windows, target_os = "macos", target_arch = "aarch64")))]
            Self::Portable(_) => "suzaku-linux-x86_64.tar.gz".into(),
        }
    }
}

pub(super) struct Pending {
    pub version: String,
    pub name: String,
    package: Package,
    target: Target,
    folder: TempDir,
}

impl Pending {
    pub fn new(manifest: &Manifest) -> Result<Self, &'static str> {
        let target = Target::current()?;
        let name = target.asset(manifest);
        let package = manifest.packages.get(&name).ok_or(INVALID)?.clone();
        match &target {
            #[cfg(target_os = "linux")]
            Target::AppImage(image) => {
                tempfile::tempdir_in(image.parent()?).map_err(|_| DISK)?;
            }
            Target::Portable(dir) => {
                validate_installed(dir).map_err(|_| DISK)?;
                tempfile::tempdir_in(dir).map_err(|_| DISK)?;
            }
            #[cfg(target_os = "macos")]
            Target::App(path) => {
                tempfile::tempdir_in(path.parent().ok_or(DISK)?).map_err(|_| DISK)?;
            }
            #[cfg(windows)]
            Target::Msi { .. } => {}
        }
        let root = crate::library::LiveLibrary::user_dir()
            .ok_or(DISK)?
            .join("updates");
        fs::create_dir_all(&root).map_err(|_| DISK)?;
        let folder = tempfile::Builder::new()
            .prefix("download-")
            .tempdir_in(root)
            .map_err(|_| DISK)?;
        Ok(Self {
            version: manifest.version.clone(),
            name,
            package,
            target,
            folder,
        })
    }

    pub fn path(&self) -> PathBuf {
        self.folder.path().join(&self.name)
    }

    #[cfg(test)]
    pub(super) fn test_ready(version: &str) -> Self {
        let folder = tempfile::tempdir().expect("tempdir for test update");
        Self {
            version: version.to_owned(),
            name: "test-update.bin".to_owned(),
            package: Package {
                size: 4,
                sha256: "a".repeat(64),
            },
            target: Target::Portable(folder.path().to_path_buf()),
            folder,
        }
    }

    pub fn install(self) -> Result<(), &'static str> {
        if Target::current()? != self.target {
            return Err(INVALID);
        }
        let path = self.path();
        self.package.verify_file(&path)?;
        match &self.target {
            #[cfg(target_os = "linux")]
            Target::AppImage(image) => image.install(&path, &self.package),
            Target::Portable(dir) => install_portable(dir, &path, &self.name).map_err(|_| DISK),
            #[cfg(target_os = "macos")]
            Target::App(app) => install_app(app, &path, self.folder.path()).map_err(|_| DISK),
            #[cfg(windows)]
            Target::Msi {
                per_user,
                default_updates,
            } => {
                let system = std::env::var_os("SystemRoot").ok_or(DISK)?;
                let mut cmd =
                    std::process::Command::new(PathBuf::from(system).join("System32/msiexec.exe"));
                cmd.arg("/i")
                    .arg(&path)
                    .args(["/passive", "/norestart", "ALLUSERS=2"]);
                if *per_user {
                    cmd.arg("MSIINSTALLPERUSER=1");
                }
                if !*default_updates {
                    cmd.arg("SUZAKUAUTOUPDATE=0");
                }
                // The main process must exit before Windows Installer can update the running file.
                let marker = if *per_user {
                    "user.install"
                } else {
                    "machine.install"
                };
                fs::write(self.folder.path().join(marker), &self.version).map_err(|_| DISK)?;
                cmd.spawn().map_err(|_| DISK)?;
                let _ = self.folder.keep();
                Ok(())
            }
        }
    }
}

/// An explicit preference in desktop_settings.json always takes precedence. An MSI can
/// change the initial default for new users without writing to anybody's settings file.
#[cfg(windows)]
pub(super) fn default_updates() -> bool {
    static DEFAULT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DEFAULT.get_or_init(|| {
        !matches!(
            Target::current(),
            Ok(Target::Msi {
                default_updates: false,
                ..
            })
        )
    })
}

/// A crash can leave a partial download. Windows Installer also consumes its package after
/// we exit. Never follow a directory link, remove an unknown file, or trust a saved filepath.
#[cfg(not(test))]
pub(super) fn cleanup(root: &Path) -> bool {
    #[cfg(windows)]
    let scope = match Target::current() {
        Ok(Target::Msi { per_user: true, .. }) => Some("user.install"),
        Ok(Target::Msi {
            per_user: false, ..
        }) => Some("machine.install"),
        Ok(Target::Portable(folder)) => {
            cleanup_backups(&folder);
            None
        }
        _ => None,
    };
    #[cfg(not(windows))]
    let scope = None;
    cleanup_downloads(
        root,
        scope,
        super::VERSION,
        Duration::from_secs(24 * 60 * 60),
    )
}

fn subdirectories(root: &Path, prefix: &str) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(move |entry| {
            (entry.file_name().to_str()?.starts_with(prefix) && entry.file_type().ok()?.is_dir())
                .then(|| entry.path())
        })
}

fn cleanup_downloads(root: &Path, scope: Option<&str>, current: &str, max_age: Duration) -> bool {
    let mut failed = false;
    for dir in subdirectories(root, "download-") {
        let mut expired = dir
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= max_age);
        if let Some(scope) = scope
            && let Ok(expected) = fs::read_to_string(dir.join(scope))
            && let (Ok(expected), Ok(actual)) = (version(&expected), version(current))
        {
            // Do not remove an installer during a prompt or a quick relaunch of the old app.
            expired |= actual >= expected;
            failed |= expired && actual < expected;
        }
        if !expired {
            continue;
        }
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let dmg = name.strip_prefix("Suzaku-").and_then(|n| {
                n.strip_suffix("-macos-arm64.dmg")
                    .or_else(|| n.strip_suffix("-macos-arm64-unnotarized.dmg"))
            });
            if matches!(
                name,
                MSI | "user.install"
                    | "machine.install"
                    | "suzaku-windows-x86_64.zip"
                    | "suzaku-macos-aarch64.tar.gz"
                    | "suzaku-linux-x86_64.AppImage"
                    | "suzaku-linux-aarch64.AppImage"
                    | "suzaku-linux-x86_64.tar.gz"
                    | "suzaku-linux-aarch64.tar.gz"
            ) || dmg.is_some_and(|v| version(v).is_ok())
            {
                let _ = fs::remove_file(entry.path());
            }
        }
        let _ = fs::remove_dir(dir);
    }
    failed
}

/// Windows may keep the old executable mapped until process exit. A backup without
/// the success marker might be the only working copy after a failed rollback.
#[cfg(any(windows, test))]
fn cleanup_backups(folder: &Path) {
    for dir in subdirectories(folder, ".suzaku-backup-") {
        let marker = dir.join("replaced");
        if !marker.is_file() {
            continue;
        }
        for name in BINARIES {
            let _ = fs::remove_file(dir.join(name));
        }
        if BINARIES.iter().all(|name| !dir.join(name).exists()) {
            let _ = fs::remove_file(marker);
            let _ = fs::remove_dir(dir);
        }
    }
}

fn validate_installed(folder: &Path) -> io::Result<()> {
    for binary in BINARIES {
        if !folder.join(binary).symlink_metadata()?.is_file() {
            return Err(io::Error::other(INVALID));
        }
    }
    Ok(())
}

fn stage_file(input: impl Read, path: &Path) -> io::Result<()> {
    const LIMIT: u64 = 512 * 1024 * 1024;
    // create_new also rejects a second archive entry for the same executable.
    let mut out = File::create_new(path)?;
    let size = io::copy(&mut input.take(LIMIT + 1), &mut out)?;
    if size == 0 || size > LIMIT {
        return Err(io::Error::other(INVALID));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.extension().is_some_and(|ext| ext == "LICENSE") {
            0o644
        } else {
            0o755
        };
        out.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    out.sync_all()
}

#[cfg(not(windows))]
fn unpack(path: &Path, name: &str, staging: &Path) -> io::Result<()> {
    let prefix = name
        .strip_suffix(".tar.gz")
        .ok_or_else(|| io::Error::other(INVALID))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(File::open(path)?));
    for entry in archive.entries()? {
        let entry = entry?;
        for binary in BINARIES.into_iter().chain(MEDIA_FILES.iter().copied()) {
            if entry.path()?.as_ref() == Path::new(prefix).join(binary) {
                if !entry.header().entry_type().is_file() {
                    return Err(io::Error::other(INVALID));
                }
                stage_file(entry, &staging.join(binary))?;
                break;
            }
        }
    }
    validate_installed(staging)
}

#[cfg(windows)]
fn unpack(path: &Path, name: &str, staging: &Path) -> io::Result<()> {
    let prefix = name
        .strip_suffix(".zip")
        .ok_or_else(|| io::Error::other(INVALID))?;
    let mut zip = zip::ZipArchive::new(File::open(path)?)?;
    for index in 0..zip.len() {
        let file = zip.by_index(index)?;
        let matched = {
            let entry_name = file.name()?;
            BINARIES
                .iter()
                .copied()
                .find(|binary| entry_name.as_ref() == format!("{prefix}/{binary}"))
        };
        if let Some(binary) = matched {
            if !file.is_file() || file.is_symlink() {
                return Err(io::Error::other(INVALID));
            }
            stage_file(file, &staging.join(binary))?;
        }
    }
    validate_installed(staging)
}

fn install_portable(folder: &Path, package: &Path, name: &str) -> io::Result<()> {
    validate_installed(folder)?;
    let staging = tempfile::tempdir_in(folder)?;
    unpack(package, name, staging.path())?;
    let mut files = BINARIES.to_vec();
    // Old archives have no helpers. New ones must carry the complete set.
    if MEDIA_FILES
        .iter()
        .any(|name| staging.path().join(name).exists())
    {
        for &name in MEDIA_FILES {
            if !staging.path().join(name).is_file() {
                return Err(io::Error::other(INVALID));
            }
            match folder.join(name).symlink_metadata() {
                Ok(meta) if meta.is_file() => (),
                Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                _ => return Err(io::Error::other(INVALID)),
            }
            files.push(name);
        }
    }
    replace(folder, staging.path(), &files)
}

/// Only replace the known programs. Keep backups on the same volume until every move succeeds.
fn replace(folder: &Path, staging: &Path, names: &[&str]) -> io::Result<()> {
    let backup = tempfile::Builder::new()
        .prefix(".suzaku-backup-")
        .tempdir_in(folder)?;
    for (i, name) in names.iter().enumerate() {
        let dest = folder.join(name);
        let result = match fs::rename(&dest, backup.path().join(name)) {
            Ok(()) => fs::rename(staging.join(name), &dest),
            Err(err) if err.kind() == io::ErrorKind::NotFound && MEDIA_FILES.contains(name) => {
                fs::rename(staging.join(name), &dest)
            }
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            for prior in names[..=i].iter().rev() {
                let old = backup.path().join(prior);
                // A successfully added helper has no previous copy. Move it
                // back to staging too, without touching a failed destination.
                let target = folder.join(prior);
                if (*prior != *name && fs::rename(&target, staging.join(prior)).is_err())
                    || (old.exists() && fs::rename(old, target).is_err())
                {
                    // A failed rollback must never discard the last working copy.
                    let _ = backup.keep();
                    return Err(io::Error::other(
                        "Could not restore the original program files",
                    ));
                }
            }
            return Err(err);
        }
    }
    #[cfg(windows)]
    if names == BINARIES {
        // Do not let TempDir remove the success marker while the old executable is locked.
        let _ = File::create_new(backup.path().join("replaced"));
        let _ = backup.keep();
        cleanup_backups(folder);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn install_app(app: &Path, image: &Path, work: &Path) -> io::Result<()> {
    use std::process::Command;
    let parent = app.parent().ok_or_else(|| io::Error::other(INVALID))?;
    let name = app
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::other(INVALID))?;
    let staging = tempfile::tempdir_in(parent)?;
    let mount = work.join("mount");
    fs::create_dir(&mount)?;
    if !Command::new("/usr/bin/hdiutil")
        .args(["attach", "-quiet", "-readonly", "-nobrowse", "-mountpoint"])
        .arg(&mount)
        .arg(image)
        .status()?
        .success()
    {
        return Err(io::Error::other(INVALID));
    }
    let staged = staging.path().join(name);
    let copy = Command::new("/usr/bin/ditto")
        .arg(mount.join("Suzaku.app"))
        .arg(&staged)
        .status();
    let detached = Command::new("/usr/bin/hdiutil")
        .args(["detach", "-quiet"])
        .arg(&mount)
        .status()?;
    if !detached.success()
        || !copy?.success()
        || !Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&staged)
            .status()?
            .success()
    {
        return Err(io::Error::other(INVALID));
    }
    validate_installed(&staged.join("Contents/MacOS"))?;
    replace(parent, staging.path(), &[name])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires SUZAKU_RELEASE_FIXTURE pointing to a complete signed release"]
    fn signed_release_updates_a_disposable_portable_installation() {
        let files = PathBuf::from(std::env::var_os("SUZAKU_RELEASE_FIXTURE").unwrap());
        let release = super::super::feed::release_fixture(&files);
        assert_eq!(release.packages.len(), 8);
        for (name, package) in &release.packages {
            assert_eq!(Path::new(name).file_name().unwrap(), name.as_str());
            package.verify_file(&files.join(name)).unwrap();
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let name = Target::Portable(dir.to_owned()).asset(&release);
        for binary in BINARIES {
            fs::write(dir.join(binary), b"old").unwrap();
        }
        fs::write(dir.join("notes"), b"keep").unwrap();
        install_portable(dir, &files.join(&name), &name).unwrap();
        for binary in BINARIES {
            assert!(dir.join(binary).metadata().unwrap().len() > 1024);
        }
        assert_eq!(fs::read(dir.join("notes")).unwrap(), b"keep");
        assert!(!dir.join("README.md").exists());
    }

    #[test]
    fn staged_installers_live_until_the_upgrade_completes_or_expires() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("download-msi");
        fs::create_dir(&dir).unwrap();
        let scope = Some("machine.install");
        for (current, expire, failed) in [
            ("0.1.0", Duration::MAX, false),
            ("0.2.0", Duration::MAX, false),
            ("0.1.0", Duration::ZERO, true),
        ] {
            fs::write(dir.join("machine.install"), "0.2.0").unwrap();
            fs::write(dir.join(MSI), b"installer").unwrap();
            fs::write(dir.join("unrelated"), b"keep").unwrap();
            assert_eq!(cleanup_downloads(root, scope, current, expire), failed);
            assert_eq!(dir.join(MSI).exists(), current == "0.1.0" && !failed);
            assert!(dir.join("unrelated").is_file());
        }
    }

    #[test]
    fn only_explicitly_replaced_programs_can_be_cleaned_up() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join(".suzaku-backup-old");
        fs::create_dir(&dir).unwrap();
        for name in BINARIES {
            fs::write(dir.join(name), b"old").unwrap();
        }
        cleanup_backups(root);
        validate_installed(&dir).unwrap();
        fs::write(dir.join("replaced"), b"").unwrap();
        cleanup_backups(root);
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_ignores_directory_links() {
        let tmp = tempfile::tempdir().unwrap();
        let actual = tmp.path().join("library");
        fs::create_dir(&actual).unwrap();
        fs::write(actual.join(MSI), b"keep").unwrap();
        std::os::unix::fs::symlink(&actual, tmp.path().join("download-link")).unwrap();
        cleanup_downloads(tmp.path(), None, "0.1.0", Duration::ZERO);
        assert_eq!(fs::read(actual.join(MSI)).unwrap(), b"keep");
    }

    #[test]
    fn failure_partway_through_an_upgrade_restores_every_program_and_leaves_user_files_alone() {
        let root = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir_in(root.path()).unwrap();
        let names = ["desktop", "server", "cli"];
        for name in names {
            fs::write(root.path().join(name), b"old").unwrap();
        }
        fs::write(root.path().join("notes"), b"keep").unwrap();
        for name in &names[..2] {
            fs::write(stage.path().join(name), b"new").unwrap();
        }
        assert!(replace(root.path(), stage.path(), &names).is_err());
        for name in names {
            assert_eq!(fs::read(root.path().join(name)).unwrap(), b"old");
        }
        fs::write(stage.path().join("cli"), b"new").unwrap();
        replace(root.path(), stage.path(), &names).unwrap();
        for name in names {
            assert_eq!(fs::read(root.path().join(name)).unwrap(), b"new");
        }
        assert_eq!(fs::read(root.path().join("notes")).unwrap(), b"keep");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portable_media_is_installed_as_a_set_and_rolls_back_on_failure() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        for binary in BINARIES {
            fs::write(dir.join(binary), b"old").unwrap();
        }
        fs::write(dir.join("ffmpeg"), b"keep").unwrap();
        let path = dir.join("app.tar.gz");
        for count in [1, MEDIA_FILES.len()] {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                File::create(&path).unwrap(),
                flate2::Compression::fast(),
            ));
            for name in BINARIES
                .into_iter()
                .chain(MEDIA_FILES.iter().take(count).copied())
            {
                let mut header = tar::Header::new_gnu();
                header.set_mode(0o755);
                header.set_size(3);
                header.set_cksum();
                tar.append_data(&mut header, format!("app/{name}"), b"new".as_slice())
                    .unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
            if count == 1 {
                assert!(install_portable(dir, &path, "app.tar.gz").is_err());
                assert_eq!(fs::read(dir.join("suzaku")).unwrap(), b"old");
            }
        }
        symlink("ffmpeg", dir.join(MEDIA_FILES[0])).unwrap();
        assert!(install_portable(dir, &path, "app.tar.gz").is_err());
        fs::remove_file(dir.join(MEDIA_FILES[0])).unwrap();
        install_portable(dir, &path, "app.tar.gz").unwrap();
        fs::write(dir.join(MEDIA_FILES[0]), b"old").unwrap();
        install_portable(dir, &path, "app.tar.gz").unwrap();
        for &name in MEDIA_FILES {
            let file = dir.join(name);
            assert_eq!(fs::read(&file).unwrap(), b"new");
            assert_eq!(
                file.metadata().unwrap().permissions().mode() & 0o111 != 0,
                !name.ends_with(".LICENSE")
            );
        }
        assert_eq!(fs::read(dir.join("ffmpeg")).unwrap(), b"keep");
        let stage = tempfile::tempdir_in(dir).unwrap();
        fs::rename(dir.join(MEDIA_FILES[0]), stage.path().join(MEDIA_FILES[0])).unwrap();
        assert!(replace(dir, stage.path(), MEDIA_FILES).is_err());
        assert!(!dir.join(MEDIA_FILES[0]).exists());
        assert!(dir.join(MEDIA_FILES[1]).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn portable_updates_extract_only_the_expected_binaries_and_reject_incomplete_sets() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("app.tar.gz");
        let install = root.path().join("programs");
        fs::create_dir(&install).unwrap();
        for binary in BINARIES {
            fs::write(install.join(binary), b"old").unwrap();
        }
        for complete in [false, true] {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                File::create(&path).unwrap(),
                flate2::Compression::fast(),
            ));
            for name in BINARIES
                .into_iter()
                .take(if complete { 3 } else { 2 })
                .chain(["unrelated", "notes"])
            {
                let mut header = tar::Header::new_gnu();
                header.set_mode(0o644);
                header.set_size(3);
                header.set_cksum();
                tar.append_data(&mut header, format!("app/{name}"), b"new".as_slice())
                    .unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
            assert_eq!(
                install_portable(&install, &path, "app.tar.gz").is_ok(),
                complete
            );
            for binary in BINARIES {
                let file = install.join(binary);
                assert_eq!(
                    fs::read(&file).unwrap(),
                    if complete { b"new" } else { b"old" }
                );
                if complete {
                    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o755);
                }
            }
            assert!(!install.join("notes").exists());
            assert!(!install.join("unrelated").exists());
        }
    }
}
