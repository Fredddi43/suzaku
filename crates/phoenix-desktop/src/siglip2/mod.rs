//! On-device quantized ONNX SigLIP2 natural-language visual search and semantic image
//! similarity. Model artifacts live in the user's models folder; the shared ONNX Runtime
//! binary lives under Suzaku's own data folder (shared with WD3 so it is never downloaded twice).
//! All downloads, SHA256 checks, ONNX inference, and index I/O run strictly off the UI thread.

pub(crate) mod backfill;
pub(crate) mod inference;
pub(crate) mod setup;
pub(crate) mod tokenizer;
pub(crate) mod ui;

pub(crate) use setup::{Setup, Status};
pub(crate) use ui::visual_search_card;

use std::fs;
use std::path::{Path, PathBuf};

use phoenix_ai::local_models::{
    DownloadControl, DownloadOutcome, check_models_dir_path, part_path, verified_marker,
};

use crate::wd3::{Artifact, err, remove_if_present, runtime, write_atomic};

/// Canonical model identifier used for folder layout and `ai_jobs` tracking.
pub const MODEL_ID: &str = "siglip2-base-patch16-224";
/// Canonical `ai_jobs.job_kind` for SigLIP2 image embeddings.
pub const JOB_KIND: &str = "siglip2_embed";
/// Expected embedding vector dimension for `siglip2-base-patch16-224`.
pub const EMBEDDING_DIM: usize = 768;

const MODEL_BASE: &str = "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/dedd1e35000301332db9d8d769b3c0f9d5af72ad";

pub(crate) const VISION_MODEL: Artifact = Artifact {
    name: "vision_model_quantized.onnx",
    bytes: 94_553_333,
    sha: "5f2b401c1a4fc095702a5d45348e17ad46c4f87064085365b43c6e8eaa5c0070",
};
const VISION_REMOTE: &str = "onnx/vision_model_quantized.onnx";

pub(crate) const TEXT_MODEL: Artifact = Artifact {
    name: "text_model_quantized.onnx",
    bytes: 283_438_275,
    sha: "3a0603d3a00c05a80a6ded4743c16aaac7b1e62cdcc7e362e7ce418659b96400",
};
const TEXT_REMOTE: &str = "onnx/text_model_quantized.onnx";

pub(crate) const TOKENIZER: Artifact = Artifact {
    name: "tokenizer.model",
    bytes: 4_241_003,
    sha: "61a7b147390c64585d6c3543dd6fc636906c9af3865a5548f27f31aee1d4c8e2",
};

const READY_RECEIPT: &str = "siglip2-ready";

fn receipt_payload() -> String {
    format!("{}:{}:{}", VISION_MODEL.sha, TEXT_MODEL.sha, TOKENIZER.sha)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    Runtime,
    Tokenizer,
    VisionModel,
    TextModel,
    Testing,
}

/// Verified installation unit pairing the shared ONNX Runtime with the pinned SigLIP2 artifacts.
/// The `siglip2-ready` receipt is written only after a synthetic image + text self-test succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    pub(crate) model: PathBuf,
    pub(crate) runtime: PathBuf,
    pub(crate) platform: runtime::Runtime,
}

impl Install {
    pub fn new(models: &Path, data: &Path) -> Option<Self> {
        let platform = runtime::current()?;
        Some(Self {
            model: models.join(MODEL_ID),
            runtime: runtime::runtime_dir(data, platform)?,
            platform,
        })
    }

    pub(crate) fn receipt(&self) -> PathBuf {
        self.runtime.join(READY_RECEIPT)
    }

    pub fn installed(&self) -> bool {
        VISION_MODEL.present(&self.model)
            && TEXT_MODEL.present(&self.model)
            && TOKENIZER.present(&self.model)
            && runtime::is_present(&self.runtime, self.platform)
            && fs::read_to_string(self.receipt()).is_ok_and(|s| s == receipt_payload())
    }

    pub fn download_bytes(&self) -> u64 {
        let runtime_bytes = if runtime::is_present(&self.runtime, self.platform) {
            0
        } else {
            self.platform.archive.bytes
        };
        VISION_MODEL.bytes + TEXT_MODEL.bytes + TOKENIZER.bytes + runtime_bytes
    }

    pub(crate) fn check_storage(&self, protected: &[&Path]) -> Result<(), String> {
        let roots: Vec<_> = protected
            .iter()
            .filter_map(|p| p.canonicalize().ok())
            .collect();
        let roots: Vec<_> = roots.iter().map(PathBuf::as_path).collect();
        for dir in [&self.runtime, &self.model] {
            check_models_dir_path(dir, protected).map_err(err)?;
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

    pub(crate) fn prepare(&self, protected: &[&Path]) -> Result<(), String> {
        self.check_storage(protected)?;
        for dir in [&self.runtime, &self.model] {
            fs::create_dir_all(dir).map_err(err)?;
            tempfile::NamedTempFile::new_in(dir)
                .map_err(|e| format!("Cannot write to {}. {e}", dir.display()))?;
        }
        Ok(())
    }

    pub(crate) fn cancel_partial(&self, stage: Stage, protected: &[&Path]) -> Result<(), String> {
        self.check_storage(protected)?;
        let (dir, artifact) = match stage {
            Stage::Runtime => (&self.runtime, self.platform.archive),
            Stage::Tokenizer => (&self.model, TOKENIZER),
            Stage::VisionModel => (&self.model, VISION_MODEL),
            Stage::TextModel => (&self.model, TEXT_MODEL),
            Stage::Testing => return Ok(()),
        };
        let part = part_path(&dir.join(artifact.name));
        if part.symlink_metadata().is_ok_and(|m| !m.is_file()) {
            return Err("Cannot remove a non-file at the partial download path".into());
        }
        remove_if_present(&part).map_err(err)
    }

    /// Removes the SigLIP2 model files and ready receipt, leaving the shared ONNX Runtime intact
    /// so WD3 auto-tagging continues working if installed.
    pub(crate) fn remove_model(&self, protected: &[&Path]) -> Result<(), String> {
        self.check_storage(protected)?;
        for dir in [&self.model, &self.runtime] {
            if dir
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                return Err(format!(
                    "Refusing to remove files through symlinked folder {}",
                    dir.display()
                ));
            }
        }
        for artifact in [VISION_MODEL, TEXT_MODEL, TOKENIZER] {
            let base = self.model.join(artifact.name);
            for path in [&base, &part_path(&base), &verified_marker(&base)] {
                if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
                    return Err(format!(
                        "Refusing to remove non-regular file {}",
                        path.display()
                    ));
                }
                remove_if_present(path).map_err(err)?;
            }
        }
        let receipt = self.receipt();
        if receipt.symlink_metadata().is_ok_and(|m| !m.is_file()) {
            return Err(format!(
                "Refusing to remove non-regular file {}",
                receipt.display()
            ));
        }
        remove_if_present(&receipt).map_err(err)?;
        let _ = fs::remove_dir(&self.model);
        Ok(())
    }

    pub fn setup(
        &self,
        protected: &[&Path],
        control: &DownloadControl,
        mut progress: impl FnMut(Stage),
    ) -> Result<DownloadOutcome, String> {
        self.prepare(protected)?;
        progress(Stage::Runtime);
        match runtime::ensure_runtime(&self.runtime, self.platform, control)? {
            DownloadOutcome::Completed(_) => {}
            other => return Ok(other),
        }
        for (stage, artifact, remote) in [
            (Stage::Tokenizer, TOKENIZER, TOKENIZER.name),
            (Stage::VisionModel, VISION_MODEL, VISION_REMOTE),
            (Stage::TextModel, TEXT_MODEL, TEXT_REMOTE),
        ] {
            progress(stage);
            let url = format!("{MODEL_BASE}/{remote}");
            match artifact.fetch_url(&url, &self.model, control)? {
                DownloadOutcome::Completed(_) => {}
                other => return Ok(other),
            }
        }
        progress(Stage::Testing);
        let engine = self.open_verified()?;
        engine.self_test().map_err(err)?;
        if control.is_cancelled() {
            return Ok(DownloadOutcome::Cancelled);
        }
        let payload = receipt_payload();
        write_atomic(&self.runtime, READY_RECEIPT, payload.as_bytes(), 512).map_err(err)?;
        Ok(DownloadOutcome::Completed(self.model.clone()))
    }
}

/// Ensures our artifact constants stay pinned and well-formed.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_artifacts_are_well_formed_and_reject_corrupt_or_library_paths() {
        for art in [VISION_MODEL, TEXT_MODEL, TOKENIZER] {
            assert_eq!(art.sha.len(), 64, "{}", art.name);
            assert!(
                art.sha.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
                "{}",
                art.name
            );
            assert!(art.bytes > 0);
        }

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let lib = tmp.path().join("Photos.library");
        let bad = Install::new(&lib, &data).unwrap();
        assert!(bad.prepare(&[]).is_err());
        assert!(!lib.exists());

        let install = Install::new(&tmp.path().join("models"), &data).unwrap();
        install.prepare(&[]).unwrap();
        assert!(!install.installed());
        // Corrupt file with matching marker fails full SHA256 verify.
        let fake = Artifact {
            name: "fake.onnx",
            bytes: 3,
            sha: VISION_MODEL.sha,
        };
        let path = install.model.join(fake.name);
        fs::write(&path, b"bad").unwrap();
        fs::write(verified_marker(&path), VISION_MODEL.sha).unwrap();
        assert!(fake.present(&install.model));
        assert!(fake.verify(&install.model).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_into_library_or_model_file() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("MyLibrary");
        fs::create_dir_all(&lib).unwrap();
        let data = tmp.path().join("data");
        let models_link = tmp.path().join("models_link");
        std::os::unix::fs::symlink(&lib, &models_link).unwrap();
        let install = Install::new(&models_link, &data).unwrap();
        assert!(install.prepare(&[&lib]).is_err());
        assert!(lib.read_dir().unwrap().next().is_none());
    }

    #[test]
    fn remove_model_deletes_model_files_and_receipt_but_keeps_shared_runtime() {
        let tmp = tempfile::tempdir().unwrap();
        let install = Install::new(&tmp.path().join("models"), &tmp.path().join("data")).unwrap();
        install.prepare(&[]).unwrap();
        let shared_lib = install.runtime.join(install.platform.library.name);
        fs::write(&shared_lib, b"runtime").unwrap();
        fs::write(install.receipt(), receipt_payload()).unwrap();
        fs::write(install.model.join(TOKENIZER.name), b"tok").unwrap();
        fs::write(install.model.join(VISION_MODEL.name), b"vis").unwrap();
        fs::write(install.model.join(TEXT_MODEL.name), b"txt").unwrap();

        install.remove_model(&[]).unwrap();
        assert!(!install.receipt().exists());
        assert!(!install.model.join(TOKENIZER.name).exists());
        assert!(!install.model.join(VISION_MODEL.name).exists());
        assert!(!install.model.join(TEXT_MODEL.name).exists());
        assert!(
            shared_lib.exists(),
            "shared ONNX Runtime must remain intact for WD3"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remove_model_refuses_to_delete_through_symlinked_model_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let victim_dir = tmp.path().join("victim");
        fs::create_dir_all(&victim_dir).unwrap();
        let victim_file = victim_dir.join(TOKENIZER.name);
        fs::write(&victim_file, b"keep-me").unwrap();

        let models = tmp.path().join("models");
        fs::create_dir_all(&models).unwrap();
        let install = Install::new(&models, &tmp.path().join("data")).unwrap();
        std::os::unix::fs::symlink(&victim_dir, &install.model).unwrap();

        assert!(install.remove_model(&[]).is_err());
        assert_eq!(fs::read(&victim_file).unwrap(), b"keep-me");
    }
}
