//! On-demand, local WD EVA02 inference. The model and vocabulary follow the user's
//! models folder. Executable code is always installed under Suzaku's own data folder.
//! All disk access, downloads and inference happen on workers.

mod inference;
mod runtime;
mod setup;
mod ui;

pub(crate) use setup::{Setup, Status};
pub(crate) use ui::auto_tagging_tab;

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use phoenix_ai::local_models::{
    DownloadControl, DownloadOutcome, check_models_dir_path, download_file, is_marked_verified,
    part_path, sha256_file, verified_marker,
};

pub const MODEL_ID: &str = "wd-eva02-large-tagger-v3";
const MODEL_BASE: &str = "https://huggingface.co/SmilingWolf/wd-eva02-large-tagger-v3/resolve/b25b82a03f7282e41aa2f257a52c7583b710bd1c";
const ORT_BASE: &str = "https://github.com/microsoft/onnxruntime/releases/download/v1.23.2";
const MODEL: Artifact = Artifact {
    name: "model.onnx",
    bytes: 1_260_435_999,
    sha: "9e768793060c7939b277ccb382783e8670e8a042d29d77aa736be0c8cc898bfc",
};
const VOCAB: Artifact = Artifact {
    name: "selected_tags.csv",
    bytes: 308_468,
    sha: "298633d94d0031d2081c0893f29c82eab7f0df00b08483ba8f29d1e979441217",
};
const NOTICES: [&str; 2] = ["LICENSE", "ThirdPartyNotices.txt"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Artifact {
    name: &'static str,
    bytes: u64,
    sha: &'static str,
}

impl Artifact {
    fn present(self, dir: &Path) -> bool {
        let p = dir.join(self.name);
        regular_file(&p, self.bytes) && is_marked_verified(&p, self.sha)
    }

    /// Always rehash before loading a model or native library. The sidecar only
    /// speeds up the status check, never the decision to execute native code.
    fn verify(self, dir: &Path) -> Result<PathBuf, String> {
        let p = dir.join(self.name);
        if regular_file(&p, self.bytes)
            && sha256_file(&p, None).map_err(err)?.as_deref() == Some(self.sha)
        {
            Ok(p)
        } else {
            Err(format!(
                "{} is missing or damaged. Run setup again to repair it.",
                self.name
            ))
        }
    }

    fn fetch(
        self,
        base: &str,
        dir: &Path,
        control: &DownloadControl,
    ) -> Result<DownloadOutcome, String> {
        let path = dir.join(self.name);
        // Never write through an alias in a custom model directory. Force a
        // hash on repair, even for a damaged file with the original length.
        for p in [&path, &part_path(&path), &verified_marker(&path)] {
            if p.symlink_metadata().is_ok_and(|m| !m.is_file()) {
                return Err(format!(
                    "Choose a different models folder. {} is not a regular file.",
                    p.display()
                ));
            }
        }
        remove_if_present(&verified_marker(&path)).map_err(err)?;
        download_file(
            &format!("{base}/{}", self.name),
            &path,
            self.bytes,
            self.sha,
            control,
        )
        .map_err(|e| format!("Could not download {}. {e}", self.name))
    }
}

fn regular_file(path: &Path, len: u64) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() == len)
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn remove_if_present(p: &Path) -> io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// A runtime and model are a unit. The ready receipt is written only after a
/// complete inference pass on a synthetic input, never from an arbitrary *.onnx.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    model: PathBuf,
    runtime: PathBuf,
    platform: runtime::Runtime,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    Runtime,
    Vocabulary,
    Model,
    Testing,
}

impl Install {
    pub fn new(models: &Path, data: &Path) -> Option<Self> {
        let platform = runtime::current()?;
        Some(Self {
            model: models.join(MODEL_ID),
            runtime: data
                .join("onnxruntime")
                .join(Path::new(platform.archive.name).file_stem()?),
            platform,
        })
    }

    fn receipt(&self) -> PathBuf {
        self.runtime.join("wd3-ready")
    }

    pub fn installed(&self) -> bool {
        let lib = self.platform.library;
        MODEL.present(&self.model)
            && VOCAB.present(&self.model)
            && regular_file(&self.runtime.join(lib.name), lib.bytes)
            && NOTICES.iter().all(|n| self.runtime.join(n).is_file())
            && fs::read_to_string(self.receipt()).is_ok_and(|s| s == MODEL.sha)
    }

    pub fn download_bytes(&self) -> u64 {
        MODEL.bytes + VOCAB.bytes + self.platform.archive.bytes
    }

    fn check_storage(&self, protected: &[&Path]) -> Result<(), String> {
        let roots: Vec<_> = protected
            .iter()
            .filter_map(|p| p.canonicalize().ok())
            .collect();
        let roots: Vec<_> = roots.iter().map(PathBuf::as_path).collect();
        for dir in [&self.runtime, &self.model] {
            check_models_dir_path(dir, protected).map_err(err)?;
            // Check the existing ancestor before creating missing components:
            // an alias pointing into the live library must not receive files.
            let ancestor = dir
                .ancestors()
                .find(|p| p.exists())
                .ok_or("Models drive is unavailable")?;
            let real = ancestor
                .canonicalize()
                .map_err(err)?
                .join(dir.strip_prefix(ancestor).map_err(err)?);
            check_models_dir_path(&real, &roots).map_err(err)?;
        }
        Ok(())
    }

    fn prepare(&self, protected: &[&Path]) -> Result<(), String> {
        self.check_storage(protected)?;
        for dir in [&self.runtime, &self.model] {
            fs::create_dir_all(dir).map_err(err)?;
            tempfile::NamedTempFile::new_in(dir)
                .map_err(|e| format!("Cannot write to {}. {e}", dir.display()))?;
        }
        Ok(())
    }

    // Only a paused transfer owns a partial. A failed folder validation must
    // never make Dismiss remove files from the rejected location.
    fn cancel_partial(&self, stage: Stage, protected: &[&Path]) -> Result<(), String> {
        self.check_storage(protected)?;
        let (dir, artifact) = match stage {
            Stage::Runtime => (&self.runtime, self.platform.archive),
            Stage::Vocabulary => (&self.model, VOCAB),
            Stage::Model => (&self.model, MODEL),
            Stage::Testing => return Ok(()),
        };
        let part = part_path(&dir.join(artifact.name));
        if part.symlink_metadata().is_ok_and(|m| !m.is_file()) {
            return Err("Cannot remove a non-file at the partial download path".into());
        }
        remove_if_present(&part).map_err(err)
    }

    pub fn setup(
        &self,
        protected: &[&Path],
        control: &DownloadControl,
        mut progress: impl FnMut(Stage),
    ) -> Result<DownloadOutcome, String> {
        self.prepare(protected)?;
        let platform = self.platform;
        progress(Stage::Runtime);
        if platform.library.verify(&self.runtime).is_err()
            || !NOTICES.iter().all(|n| self.runtime.join(n).is_file())
        {
            let archive = match platform.archive.fetch(ORT_BASE, &self.runtime, control)? {
                DownloadOutcome::Completed(p) => p,
                other => return Ok(other),
            };
            self.extract_runtime(&archive)?;
            let _ = fs::remove_file(&archive);
            let _ = fs::remove_file(verified_marker(&archive));
        }
        for (stage, f) in [(Stage::Vocabulary, VOCAB), (Stage::Model, MODEL)] {
            progress(stage);
            match f.fetch(MODEL_BASE, &self.model, control)? {
                DownloadOutcome::Completed(_) => {}
                other => return Ok(other),
            }
        }
        progress(Stage::Testing);
        // Both data files have just been fully hashed by fetch. The native
        // library is separately verified immediately before loading it.
        let tagger = self.open_verified(0.35, 0.85)?;
        let scores = tagger.backend().test_input().map_err(err)?;
        tagger.predict(&scores).map_err(err)?;
        if control.is_cancelled() {
            return Ok(DownloadOutcome::Cancelled);
        }
        write_atomic(&self.runtime, "wd3-ready", MODEL.sha.as_bytes(), 64).map_err(err)?;
        Ok(DownloadOutcome::Completed(self.model.clone()))
    }

    fn extract_runtime(&self, archive: &Path) -> Result<(), String> {
        let root = archive
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("Invalid runtime archive name")?;
        let lib = self.platform.library;
        let wanted = [
            (format!("{root}/lib/{}", lib.name), lib.name, lib.bytes),
            (format!("{root}/LICENSE"), NOTICES[0], 64 * 1024),
            (
                format!("{root}/ThirdPartyNotices.txt"),
                NOTICES[1],
                2 * 1024 * 1024,
            ),
        ];
        let file = File::open(archive).map_err(err)?;
        let scratch = tempfile::tempdir_in(&self.runtime).map_err(err)?;
        // Neither links nor paths supplied by the archive are installed.
        #[cfg(windows)]
        {
            let mut zip = zip::ZipArchive::new(file).map_err(err)?;
            for (path, name, cap) in &wanted {
                let entry = zip.by_name(path).map_err(err)?;
                if !entry.is_file() || entry.is_symlink() {
                    return Err("Unexpected link in the ONNX Runtime package".into());
                }
                write_atomic(scratch.path(), name, entry, *cap).map_err(err)?;
            }
        }
        #[cfg(not(windows))]
        {
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
            for entry in tar.entries().map_err(err)? {
                let entry = entry.map_err(err)?;
                if !entry.header().entry_type().is_file() {
                    continue;
                }
                let path = entry.path().map_err(err)?;
                let path = path.strip_prefix(".").unwrap_or(&path);
                if let Some((_, name, cap)) = wanted.iter().find(|(p, _, _)| path == Path::new(p)) {
                    write_atomic(scratch.path(), name, entry, *cap).map_err(err)?;
                }
            }
        }
        lib.verify(scratch.path())?;
        for (_, name, cap) in wanted {
            if name == lib.name && lib.verify(&self.runtime).is_ok() {
                continue; // Windows holds loaded libraries open.
            }
            write_atomic(
                &self.runtime,
                name,
                File::open(scratch.path().join(name)).map_err(err)?,
                cap,
            )
            .map_err(err)?;
        }
        Ok(())
    }
}

fn write_atomic(dir: &Path, name: &str, reader: impl Read, limit: u64) -> io::Result<()> {
    let options = phoenix_core::atomic_fs::WriteOptions::CACHE;
    phoenix_core::atomic_fs::write_with(&dir.join(name), options, |file| {
        let size = io::copy(&mut reader.take(limit + 1), file)?;
        if size == 0 || size > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid ONNX Runtime file size",
            ));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_ai::tagger::LocalTagger;

    #[test]
    fn refuses_library_storage_and_unverified_or_corrupt_files() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let lib = tmp.path().join("Photos.library");
        let setup = Install::new(&lib, &data).unwrap();
        assert!(setup.prepare(&[]).is_err());
        assert!(!lib.exists());
        let setup = Install::new(&tmp.path().join("models"), &data).unwrap();
        setup.prepare(&[]).unwrap();
        fs::write(setup.model.join("anything.onnx"), b"anything").unwrap();
        assert!(!setup.installed());
        let artifact = Artifact {
            name: "fake.dll",
            bytes: 3,
            sha: MODEL.sha,
        };
        let path = setup.runtime.join(artifact.name);
        fs::write(&path, b"bad").unwrap();
        fs::write(verified_marker(&path), MODEL.sha).unwrap();
        assert!(artifact.present(&setup.runtime));
        assert!(artifact.verify(&setup.runtime).is_err());
    }

    #[test]
    #[ignore = "Downloads the pinned public WD3 model and ONNX runtime into SUZAKU_WD3_TEST_DIR"]
    fn verified_setup_and_local_prediction() {
        let root = PathBuf::from(
            std::env::var_os("SUZAKU_WD3_TEST_DIR").expect("set a disposable test folder"),
        );
        let setup = Install::new(&root.join("models"), &root.join("data")).unwrap();
        let control = DownloadControl::new();
        let result = setup
            .setup(&[], &control, |stage| eprintln!("WD3 stage {stage:?}"))
            .unwrap();
        assert!(matches!(result, DownloadOutcome::Completed(_)));
        assert!(setup.installed());
        let test_image = root.join("red-circle.png");
        let img = image::RgbaImage::from_fn(728, 512, |x, y| {
            if (x as i32 - 364).pow(2) + (y as i32 - 256).pow(2) < 40_000 {
                image::Rgba([226u8, 36, 26, 255])
            } else {
                image::Rgba([0, 0, 0, 0])
            }
        });
        img.save(&test_image).unwrap();
        let pack = setup.open(0.35, 0.85).unwrap();
        let out = pack.tag_image(&test_image).unwrap();
        eprintln!("WD3 predicted {:?} on a generated circle", out.tags);
        assert!(!out.tags.is_empty());
        assert!(
            out.tags
                .iter()
                .all(|t| t.category != "rating" && (0.35..=1.0).contains(&t.confidence))
        );
    }
}
