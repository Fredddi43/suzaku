//! Local models: a curated catalogue of GGUF files on Hugging Face, downloaded with the shared
//! resumable downloader ([`crate::downloader`], re-exported here) that verifies sha256 before a
//! file becomes visible, and validation for models the user points at.
//!
//! Every catalogue file is pinned to a Hugging Face commit and a size and sha256 read from that
//! commit's LFS metadata, so a download is reproducible and a corrupted or swapped file is
//! rejected rather than loaded. A download writes `<name>.part`, resumes it with an HTTP
//! `Range` request, hashes the whole file when it is complete, and only then renames it into
//! place; a half-written model is never mistaken for a finished one.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use phoenix_core::{PhoenixError, Result};

pub use crate::downloader::{
    DownloadControl, DownloadOutcome, ResumePlan, download_file, is_marked_verified, part_path,
    plan_resume, sha256_bytes, sha256_file, verified_marker,
};

// ── Catalogue ────────────────────────────────────────────────────────────────────────────

/// What a catalogue model does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalKind {
    /// Text chat only.
    Text,
    /// Chat with image input (needs the multimodal projector file next to the model).
    Vision,
}

/// One file of a catalogue model, pinned by size and sha256.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSpec {
    pub filename: &'static str,
    pub size: u64,
    /// Lower-case hex sha256 of the whole file (Hugging Face's LFS object id).
    pub sha256: &'static str,
}

/// One curated model.
#[derive(Debug, Clone, Copy)]
pub struct CatalogModel {
    pub id: &'static str,
    pub name: &'static str,
    pub kind: LocalKind,
    pub params: &'static str,
    pub quant: &'static str,
    /// Hugging Face repository, `owner/name`.
    pub repo: &'static str,
    /// The repository commit every file is read from.
    pub revision: &'static str,
    pub model: FileSpec,
    /// The multimodal projector, for vision models.
    pub mmproj: Option<FileSpec>,
    pub licence: &'static str,
    pub licence_url: &'static str,
    pub note: &'static str,
}

impl CatalogModel {
    /// The files to download: the model, then its projector.
    pub fn files(&self) -> Vec<FileSpec> {
        let mut files = vec![self.model];
        files.extend(self.mmproj);
        files
    }

    /// Bytes to download.
    pub fn download_bytes(&self) -> u64 {
        self.files().iter().map(|f| f.size).sum()
    }

    /// A rough video-memory need in GB: the weights, plus about 1 GB for an 8k-token context
    /// and compute buffers. An estimate for choosing a model, not a measurement; the real figure
    /// moves with context length and the runtime's GPU backend.
    pub fn estimated_vram_gb(&self) -> f32 {
        self.download_bytes() as f32 / 1e9 + 1.0
    }

    /// Where the URL of `file` points: pinned to [`Self::revision`].
    pub fn url(&self, file: &FileSpec) -> String {
        format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            self.repo, self.revision, file.filename
        )
    }

    /// The folder (inside the models directory) holding this model's files. Each model has its
    /// own, because two models can ship projectors with the same file name.
    pub fn dir_in(&self, models_dir: &Path) -> PathBuf {
        models_dir.join(self.id)
    }

    pub fn model_path(&self, models_dir: &Path) -> PathBuf {
        self.dir_in(models_dir).join(self.model.filename)
    }

    pub fn mmproj_path(&self, models_dir: &Path) -> Option<PathBuf> {
        self.mmproj
            .map(|m| self.dir_in(models_dir).join(m.filename))
    }

    /// Whether every file is here at its pinned size **and** was verified against its pinned
    /// sha256 by this app (the `.verified` marker a download leaves). A file of the right size that
    /// someone copied in is not "installed" until [`download_file`] has hashed it. Cheap: stats
    /// and tiny reads only.
    pub fn is_installed(&self, models_dir: &Path) -> bool {
        self.files().iter().all(|f| {
            let path = self.dir_in(models_dir).join(f.filename);
            fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == f.size)
                && is_marked_verified(&path, f.sha256)
        })
    }
}

/// The curated list, smallest first within each kind. Sizes and hashes are the Hugging Face LFS
/// metadata of the pinned commit (see the module docs for how to refresh them).
pub static CATALOG: &[CatalogModel] = &[
    CatalogModel {
        id: "qwen3-vl-2b",
        name: "Qwen3-VL 2B Instruct",
        kind: LocalKind::Vision,
        params: "2B",
        quant: "Q4_K_M",
        repo: "Qwen/Qwen3-VL-2B-Instruct-GGUF",
        revision: "52d6c8ffea26cc873ac5ad116f8631268d7eb503",
        model: FileSpec {
            filename: "Qwen3VL-2B-Instruct-Q4_K_M.gguf",
            size: 1_107_409_952,
            sha256: "089d75c52f4b7ffc56ba998ffc50aae89fcafc755f9e7208aacca281dca6c2ae",
        },
        mmproj: Some(FileSpec {
            filename: "mmproj-Qwen3VL-2B-Instruct-Q8_0.gguf",
            size: 445_053_216,
            sha256: "f9a68fabba69c3b81e153367b2c7521030b0fa8bb0de400c9599c8e6725f9c82",
        }),
        licence: "Apache-2.0",
        licence_url: "https://huggingface.co/Qwen/Qwen3-VL-2B-Instruct-GGUF",
        note: "Smallest vision model: captions on modest hardware.",
    },
    CatalogModel {
        id: "gemma3-4b",
        name: "Gemma 3 4B Instruct",
        kind: LocalKind::Vision,
        params: "4B",
        quant: "Q4_K_M",
        repo: "ggml-org/gemma-3-4b-it-GGUF",
        revision: "d0976223747697cb51e056d85c532013931fe52e",
        model: FileSpec {
            filename: "gemma-3-4b-it-Q4_K_M.gguf",
            size: 2_489_757_856,
            sha256: "882e8d2db44dc554fb0ea5077cb7e4bc49e7342a1f0da57901c0802ea21a0863",
        },
        mmproj: Some(FileSpec {
            filename: "mmproj-model-f16.gguf",
            size: 851_251_104,
            sha256: "8c0fb064b019a6972856aaae2c7e4792858af3ca4561be2dbf649123ba6c40cb",
        }),
        licence: "Gemma Terms of Use",
        licence_url: "https://ai.google.dev/gemma/terms",
        note: "Google's compact vision model. Accepting Google's Gemma terms is on you.",
    },
    CatalogModel {
        id: "qwen3-vl-4b",
        name: "Qwen3-VL 4B Instruct",
        kind: LocalKind::Vision,
        params: "4B",
        quant: "Q4_K_M",
        repo: "Qwen/Qwen3-VL-4B-Instruct-GGUF",
        revision: "1cd86afb9a95c410a6038ab3b40d8b578c892266",
        model: FileSpec {
            filename: "Qwen3VL-4B-Instruct-Q4_K_M.gguf",
            size: 2_497_281_664,
            sha256: "66358cb18bb6b3b1b6675aa412c7a88ef01d228f481184d13668e5201c730a0a",
        },
        mmproj: Some(FileSpec {
            filename: "mmproj-Qwen3VL-4B-Instruct-Q8_0.gguf",
            size: 453_974_304,
            sha256: "30ba2c7dd3127a4561b6cba9d13d0f711c91bdb38742e2f56d73c8cb596bd06d",
        }),
        licence: "Apache-2.0",
        licence_url: "https://huggingface.co/Qwen/Qwen3-VL-4B-Instruct-GGUF",
        note: "Good balance for captioning and tagging.",
    },
    CatalogModel {
        id: "qwen3-vl-8b",
        name: "Qwen3-VL 8B Instruct",
        kind: LocalKind::Vision,
        params: "8B",
        quant: "Q4_K_M",
        repo: "Qwen/Qwen3-VL-8B-Instruct-GGUF",
        revision: "f982a07559d4a2f6c8744d840bf6fccab30eea96",
        model: FileSpec {
            filename: "Qwen3VL-8B-Instruct-Q4_K_M.gguf",
            size: 5_027_784_800,
            sha256: "67d1659bfe71b89d50b45a4ad1a9e5b997e5bb16ce5da66a6a6167abd569e9e2",
        },
        mmproj: Some(FileSpec {
            filename: "mmproj-Qwen3VL-8B-Instruct-Q8_0.gguf",
            size: 752_289_728,
            sha256: "c6ba85508d82f42590e6eb77d5340369ab6fecf107a7561d809523d8aa5f3bfd",
        }),
        licence: "Apache-2.0",
        licence_url: "https://huggingface.co/Qwen/Qwen3-VL-8B-Instruct-GGUF",
        note: "The recommended default (decision D18).",
    },
    CatalogModel {
        id: "gemma3-12b",
        name: "Gemma 3 12B Instruct",
        kind: LocalKind::Vision,
        params: "12B",
        quant: "Q4_K_M",
        repo: "ggml-org/gemma-3-12b-it-GGUF",
        revision: "ec0cbabd8dbff316f659876a50202295c3c4a314",
        model: FileSpec {
            filename: "gemma-3-12b-it-Q4_K_M.gguf",
            size: 7_300_574_976,
            sha256: "7bb69bff3f48a7b642355d64a90e481182a7794707b3133890646b1efa778ff5",
        },
        mmproj: Some(FileSpec {
            filename: "mmproj-model-f16.gguf",
            size: 854_200_224,
            sha256: "30c02d056410848227001830866e0a269fcc28aaf8ca971bded494003de9f5a5",
        }),
        licence: "Gemma Terms of Use",
        licence_url: "https://ai.google.dev/gemma/terms",
        note: "Larger and slower; best descriptions of the vision models here.",
    },
    CatalogModel {
        id: "qwen3-1.7b",
        name: "Qwen3 1.7B",
        kind: LocalKind::Text,
        params: "1.7B",
        quant: "Q4_K_M",
        repo: "unsloth/Qwen3-1.7B-GGUF",
        revision: "d7f544eead698dbd1f15126ef60b45a1e1933222",
        model: FileSpec {
            filename: "Qwen3-1.7B-Q4_K_M.gguf",
            size: 1_107_409_472,
            sha256: "b139949c5bd74937ad8ed8c8cf3d9ffb1e99c866c823204dc42c0d91fa181897",
        },
        mmproj: None,
        licence: "Apache-2.0",
        licence_url: "https://huggingface.co/unsloth/Qwen3-1.7B-GGUF",
        note: "Tiny and quick; fine for simple assistant requests.",
    },
    CatalogModel {
        id: "qwen3-4b",
        name: "Qwen3 4B Instruct 2507",
        kind: LocalKind::Text,
        params: "4B",
        quant: "Q4_K_M",
        repo: "unsloth/Qwen3-4B-Instruct-2507-GGUF",
        revision: "a06e946bb6b655725eafa393f4a9745d460374c9",
        model: FileSpec {
            filename: "Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
            size: 2_497_281_120,
            sha256: "3605803b982cb64aead44f6c1b2ae36e3acdb41d8e46c8a94c6533bc4c67e597",
        },
        mmproj: None,
        licence: "Apache-2.0",
        licence_url: "https://huggingface.co/unsloth/Qwen3-4B-Instruct-2507-GGUF",
        note: "A good small assistant model.",
    },
    CatalogModel {
        id: "qwen3-8b",
        name: "Qwen3 8B",
        kind: LocalKind::Text,
        params: "8B",
        quant: "Q4_K_M",
        repo: "unsloth/Qwen3-8B-GGUF",
        revision: "a6adef130ffb23ddaf1a62fec9dced968c9bc482",
        model: FileSpec {
            filename: "Qwen3-8B-Q4_K_M.gguf",
            size: 5_027_784_512,
            sha256: "120307ba529eb2439d6c430d94104dabd578497bc7bfe7e322b5d9933b449bd4",
        },
        mmproj: None,
        licence: "Apache-2.0",
        licence_url: "https://huggingface.co/unsloth/Qwen3-8B-GGUF",
        note: "Stronger reasoning and tool use.",
    },
    CatalogModel {
        id: "qwen3-14b",
        name: "Qwen3 14B",
        kind: LocalKind::Text,
        params: "14B",
        quant: "Q4_K_M",
        repo: "unsloth/Qwen3-14B-GGUF",
        revision: "a04a82c4739b3ef5fa6da7d10261db2c67dd1985",
        model: FileSpec {
            filename: "Qwen3-14B-Q4_K_M.gguf",
            size: 9_001_753_984,
            sha256: "5eaa0870bd81ed3b58a630a271234cfa604e43ffb3a19cd68e54a80dd9d52a66",
        },
        mmproj: None,
        licence: "Apache-2.0",
        licence_url: "https://huggingface.co/unsloth/Qwen3-14B-GGUF",
        note: "Best quality here for a card with 12 GB or more.",
    },
];

pub fn catalog_find(id: &str) -> Option<&'static CatalogModel> {
    CATALOG.iter().find(|m| m.id == id)
}

/// The catalogue model whose files `model_path` is one of (inside `models_dir`), if any.
pub fn catalog_model_for_path(
    models_dir: &Path,
    model_path: &Path,
) -> Option<&'static CatalogModel> {
    CATALOG
        .iter()
        .find(|m| m.model_path(models_dir) == model_path)
}

/// Removes a catalogue model's files (and any `.part`), leaving other models alone.
pub fn remove_catalog_model(model: &CatalogModel, models_dir: &Path) -> Result<()> {
    let dir = model.dir_in(models_dir);
    for file in model.files() {
        for path in [
            dir.join(file.filename),
            part_path(&dir.join(file.filename)),
            verified_marker(&dir.join(file.filename)),
        ] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    let _ = fs::remove_dir(&dir); // only succeeds when empty
    Ok(())
}

// ── Models directory ─────────────────────────────────────────────────────────────────────

/// The part of [`validate_models_dir`] that only looks at the path (no disk access, so it is safe
/// on the UI thread): absolute, no `..`, not inside a `*.library` folder or any of `protected`.
pub fn check_models_dir_path(dir: &Path, protected: &[&Path]) -> Result<()> {
    if !dir.is_absolute() {
        return Err(PhoenixError::InvalidInput(
            "choose a full folder path".into(),
        ));
    }
    if dir.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(PhoenixError::InvalidInput(
            "the folder path must not contain ..".into(),
        ));
    }
    let in_library_folder = dir.components().any(|c| {
        matches!(c, Component::Normal(n) if n.to_string_lossy().to_ascii_lowercase().ends_with(".library"))
    });
    if in_library_folder
        || protected
            .iter()
            .any(|p| dir.starts_with(p) || p.starts_with(dir))
    {
        return Err(PhoenixError::InvalidInput(
            "models cannot be stored inside a photo library folder: pick a folder outside it"
                .into(),
        ));
    }
    Ok(())
}

/// Checks a models directory the user picked: absolute, not inside (or around) a library, a
/// directory (created when missing) the app can write to. Library folders must never receive
/// anything the app writes, so a path under a `*.library` folder or any of `protected` is refused.
pub fn validate_models_dir(dir: &Path, protected: &[&Path]) -> Result<PathBuf> {
    check_models_dir_path(dir, protected)?;
    if dir.exists() && !dir.is_dir() {
        return Err(PhoenixError::InvalidInput(
            "that path is a file, not a folder".into(),
        ));
    }
    fs::create_dir_all(dir)
        .map_err(|e| PhoenixError::InvalidInput(format!("cannot create that folder: {e}")))?;
    let probe = dir.join(".suzaku-write-test");
    fs::write(&probe, b"x")
        .map_err(|e| PhoenixError::InvalidInput(format!("that folder is not writable: {e}")))?;
    let _ = fs::remove_file(&probe);
    Ok(dir.to_path_buf())
}

// ── GGUF files the user points at ────────────────────────────────────────────────────────

/// What a GGUF file's header says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GgufInfo {
    pub version: u32,
    pub tensor_count: u64,
    pub kv_count: u64,
    /// `general.architecture` (`clip` for a multimodal projector), when found.
    pub architecture: Option<String>,
    /// `general.name`, when found.
    pub name: Option<String>,
    pub size: u64,
}

impl GgufInfo {
    /// Whether this is a multimodal projector rather than a language model.
    pub fn is_projector(&self) -> bool {
        self.architecture.as_deref() == Some("clip")
    }
}

/// How many header bytes are scanned for the architecture and name.
const GGUF_SCAN_BUDGET: u64 = 4 * 1024 * 1024;

/// Reads a GGUF header from `path`. Fails for a missing file, a non-file, a file that is not
/// GGUF, or a truncated header.
pub fn read_gguf_info(path: &Path) -> Result<GgufInfo> {
    let meta = fs::metadata(path)
        .map_err(|e| PhoenixError::InvalidInput(format!("cannot read that file: {e}")))?;
    if !meta.is_file() {
        return Err(PhoenixError::InvalidInput("that is not a file".into()));
    }
    let file = File::open(path)
        .map_err(|e| PhoenixError::InvalidInput(format!("cannot open that file: {e}")))?;
    let mut r = Limited {
        inner: std::io::BufReader::new(file),
        left: GGUF_SCAN_BUDGET,
    };
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).map_err(|_| not_gguf())?;
    if &magic != b"GGUF" {
        return Err(not_gguf());
    }
    let version = r.u32().map_err(|_| not_gguf())?;
    if !(2..=3).contains(&version) {
        return Err(PhoenixError::InvalidInput(format!(
            "unsupported GGUF version {version}"
        )));
    }
    let tensor_count = r.u64().map_err(|_| not_gguf())?;
    let kv_count = r.u64().map_err(|_| not_gguf())?;
    let mut info = GgufInfo {
        version,
        tensor_count,
        kv_count,
        architecture: None,
        name: None,
        size: meta.len(),
    };
    // The architecture is conventionally the first key; stop as soon as both are known, or the
    // scan budget runs out (a header with huge arrays before them).
    for _ in 0..kv_count.min(512) {
        let Ok(key) = r.string() else { break };
        let Ok(ty) = r.u32() else { break };
        let wanted = key == "general.architecture" || key == "general.name";
        if wanted && ty == 8 {
            let Ok(value) = r.string() else { break };
            if key == "general.architecture" {
                info.architecture = Some(value);
            } else {
                info.name = Some(value);
            }
            if info.architecture.is_some() && info.name.is_some() {
                break;
            }
        } else if r.skip_value(ty).is_err() {
            break;
        }
    }
    Ok(info)
}

fn not_gguf() -> PhoenixError {
    PhoenixError::InvalidInput("that file is not a valid GGUF model".into())
}

struct Limited<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Err(std::io::Error::other("scan budget exhausted"));
        }
        let max = buf.len().min(self.left as usize);
        let n = self.inner.read(&mut buf[..max])?;
        self.left -= n as u64;
        Ok(n)
    }
}

impl<R: Read> Limited<R> {
    fn u32(&mut self) -> std::io::Result<u32> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn u64(&mut self) -> std::io::Result<u64> {
        let mut b = [0u8; 8];
        self.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn string(&mut self) -> std::io::Result<String> {
        let len = self.u64()?;
        if len > 1 << 20 {
            return Err(std::io::Error::other("string too long"));
        }
        let mut b = vec![0u8; len as usize];
        self.read_exact(&mut b)?;
        Ok(String::from_utf8_lossy(&b).into_owned())
    }
    fn skip(&mut self, n: u64) -> std::io::Result<()> {
        std::io::copy(&mut self.by_ref().take(n), &mut std::io::sink()).and_then(|copied| {
            if copied == n {
                Ok(())
            } else {
                Err(std::io::Error::other("short read"))
            }
        })
    }
    /// Skips one value of GGUF type `ty`.
    fn skip_value(&mut self, ty: u32) -> std::io::Result<()> {
        match ty {
            0 | 1 | 7 => self.skip(1),
            2 | 3 => self.skip(2),
            4..=6 => self.skip(4),
            10..=12 => self.skip(8),
            8 => self.string().map(|_| ()),
            9 => {
                let elem = self.u32()?;
                let len = self.u64()?;
                match elem {
                    0 | 1 | 7 => self.skip(len),
                    2 | 3 => self.skip(len.saturating_mul(2)),
                    4..=6 => self.skip(len.saturating_mul(4)),
                    10..=12 => self.skip(len.saturating_mul(8)),
                    8 => {
                        for _ in 0..len {
                            self.string()?;
                        }
                        Ok(())
                    }
                    _ => Err(std::io::Error::other("nested arrays are not scanned")),
                }
            }
            _ => Err(std::io::Error::other("unknown GGUF value type")),
        }
    }
}

/// A model the user pointed at, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalModelFiles {
    pub model: PathBuf,
    pub mmproj: Option<PathBuf>,
    pub architecture: Option<String>,
    pub name: Option<String>,
}

/// Validates a user-chosen model (and optional projector): both exist and are GGUF, the model is
/// not a projector and the projector is, and a split model is given as its first shard with every
/// shard present.
pub fn validate_local_model(model: &Path, mmproj: Option<&Path>) -> Result<LocalModelFiles> {
    require_gguf_name(model)?;
    let info = read_gguf_info(model)?;
    if info.is_projector() {
        return Err(PhoenixError::InvalidInput(
            "that is a multimodal projector (mmproj) file, not a model: choose it as the vision file instead".into(),
        ));
    }
    check_shards(model)?;
    let mmproj_path = match mmproj {
        Some(p) => {
            require_gguf_name(p)?;
            let pinfo = read_gguf_info(p)?;
            if !pinfo.is_projector() {
                return Err(PhoenixError::InvalidInput(
                    "the vision file must be a multimodal projector (mmproj-….gguf), but this is a language model".into(),
                ));
            }
            Some(p.to_path_buf())
        }
        None => None,
    };
    Ok(LocalModelFiles {
        model: model.to_path_buf(),
        mmproj: mmproj_path,
        architecture: info.architecture,
        name: info.name,
    })
}

fn require_gguf_name(path: &Path) -> Result<()> {
    if path
        .extension()
        .is_none_or(|e| !e.eq_ignore_ascii_case("gguf"))
    {
        return Err(PhoenixError::InvalidInput("choose a .gguf file".into()));
    }
    Ok(())
}

/// `name-00001-of-00003.gguf` splits: llama.cpp loads from shard 1 and needs the rest beside it.
fn check_shards(model: &Path) -> Result<()> {
    let Some(stem) = model.file_stem().and_then(|s| s.to_str()) else {
        return Ok(());
    };
    let Some((prefix, tail)) = stem.rsplit_once("-of-") else {
        return Ok(());
    };
    let Some((base, index)) = prefix.rsplit_once('-') else {
        return Ok(());
    };
    let (Ok(index), Ok(total)) = (index.parse::<u32>(), tail.parse::<u32>()) else {
        return Ok(());
    };
    if index != 1 {
        return Err(PhoenixError::InvalidInput(format!(
            "this is shard {index} of {total}: choose the first shard ({base}-00001-of-{total:05}.gguf)"
        )));
    }
    let dir = model.parent().unwrap_or(Path::new("."));
    let width = prefix.len() - base.len() - 1;
    for n in 2..=total {
        let shard = dir.join(format!("{base}-{n:0width$}-of-{total:0width$}.gguf"));
        if !shard.is_file() {
            return Err(PhoenixError::InvalidInput(format!(
                "a split model is missing {}",
                shard
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::mark_verified;
    use std::collections::HashSet;

    // ── catalogue ──

    #[test]
    fn catalogue_rows_are_pinned_and_well_formed() {
        let mut ids = HashSet::new();
        for m in CATALOG {
            assert!(ids.insert(m.id), "duplicate {}", m.id);
            assert_eq!(m.revision.len(), 40, "{}: pinned to a full commit", m.id);
            assert!(
                m.revision.chars().all(|c| c.is_ascii_hexdigit()),
                "{}",
                m.id
            );
            assert!(m.repo.split('/').count() == 2, "{}", m.id);
            for f in m.files() {
                assert!(
                    f.filename.ends_with(".gguf") && !f.filename.contains('/'),
                    "{}",
                    f.filename
                );
                assert_eq!(f.sha256.len(), 64, "{}", f.filename);
                assert!(
                    f.sha256.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
                    "{}",
                    f.filename
                );
                assert!(f.size > 100_000_000, "{}", f.filename);
            }
            assert_eq!(
                m.kind == LocalKind::Vision,
                m.mmproj.is_some(),
                "{}: vision models need a projector",
                m.id
            );
            assert!(
                !m.licence.is_empty() && m.licence_url.starts_with("https://"),
                "{}",
                m.id
            );
            let url = m.url(&m.model);
            assert!(
                url.starts_with("https://huggingface.co/")
                    && url.contains(m.revision)
                    && !url.contains("/main/"),
                "{url}"
            );
        }
        assert!(
            CATALOG.iter().any(|m| m.kind == LocalKind::Vision)
                && CATALOG.iter().any(|m| m.kind == LocalKind::Text)
        );
        assert_eq!(
            catalog_find("qwen3-vl-8b").unwrap().params,
            "8B",
            "the D18 default is offered"
        );
    }

    #[test]
    fn vram_is_an_estimate_from_the_download_size() {
        let m = catalog_find("qwen3-vl-8b").unwrap();
        let gb = m.estimated_vram_gb();
        assert!((6.5..7.5).contains(&gb), "{gb}");
        assert_eq!(m.download_bytes(), 5_027_784_800 + 752_289_728);
    }

    #[test]
    fn each_model_lives_in_its_own_folder_so_projector_names_cannot_collide() {
        let dir = Path::new("/models");
        let a = catalog_find("gemma3-4b").unwrap();
        let b = catalog_find("gemma3-12b").unwrap();
        assert_eq!(a.mmproj.unwrap().filename, b.mmproj.unwrap().filename);
        assert_ne!(a.mmproj_path(dir), b.mmproj_path(dir));
    }

    #[test]
    fn installed_means_every_file_at_its_pinned_size() {
        let tmp = tempfile::tempdir().unwrap();
        let m = catalog_find("qwen3-1.7b").unwrap();
        assert!(!m.is_installed(tmp.path()));
        fs::create_dir_all(m.dir_in(tmp.path())).unwrap();
        fs::write(m.model_path(tmp.path()), b"short").unwrap();
        assert!(
            !m.is_installed(tmp.path()),
            "a truncated file is not installed"
        );
        let f = File::create(m.model_path(tmp.path())).unwrap();
        f.set_len(m.model.size).unwrap();
        assert!(
            !m.is_installed(tmp.path()),
            "the right size alone is not installed: it was never verified"
        );
        mark_verified(&m.model_path(tmp.path()), m.model.sha256).unwrap();
        assert!(m.is_installed(tmp.path()));
        mark_verified(&m.model_path(tmp.path()), &"0".repeat(64)).unwrap();
        assert!(
            !m.is_installed(tmp.path()),
            "a marker for another hash does not count"
        );
        mark_verified(&m.model_path(tmp.path()), m.model.sha256).unwrap();
        remove_catalog_model(m, tmp.path()).unwrap();
        assert!(!m.dir_in(tmp.path()).exists());
    }

    // ── models directory ──

    #[test]
    fn models_dir_validation_refuses_libraries_relative_paths_and_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ok = tmp.path().join("models");
        assert_eq!(validate_models_dir(&ok, &[]).unwrap(), ok);
        assert!(ok.is_dir());
        assert!(
            validate_models_dir(Path::new("models"), &[]).is_err(),
            "relative"
        );
        assert!(
            validate_models_dir(&tmp.path().join("a/../b"), &[]).is_err(),
            ".."
        );
        let lib = tmp.path().join("My Photos.library");
        assert!(
            validate_models_dir(&lib.join("models"), &[]).is_err(),
            "inside an Eagle library"
        );
        let protected = tmp.path().join("suzaku-lib");
        assert!(validate_models_dir(&protected.join("m"), &[&protected]).is_err());
        assert!(validate_models_dir(&tmp.path().join("other"), &[&protected.join("x")]).is_ok());
        let file = tmp.path().join("f.txt");
        fs::write(&file, b"x").unwrap();
        assert!(validate_models_dir(&file, &[]).is_err(), "a file");
        // A parent of a protected folder is refused too: a model download must not land around one.
        assert!(validate_models_dir(tmp.path(), &[&tmp.path().join("lib")]).is_err());
    }

    // ── GGUF ──

    fn gguf(arch: &str, name: Option<&str>, extra_array_first: bool) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"GGUF");
        v.extend_from_slice(&3u32.to_le_bytes());
        v.extend_from_slice(&0u64.to_le_bytes());
        let mut kvs: Vec<Vec<u8>> = Vec::new();
        let s = |x: &str| {
            let mut o = (x.len() as u64).to_le_bytes().to_vec();
            o.extend_from_slice(x.as_bytes());
            o
        };
        let kv_str = |k: &str, val: &str| {
            let mut o = s(k);
            o.extend_from_slice(&8u32.to_le_bytes());
            o.extend_from_slice(&s(val));
            o
        };
        if extra_array_first {
            // tokenizer-style array of strings ahead of the architecture
            let mut o = s("tokenizer.ggml.tokens");
            o.extend_from_slice(&9u32.to_le_bytes());
            o.extend_from_slice(&8u32.to_le_bytes());
            o.extend_from_slice(&2u64.to_le_bytes());
            o.extend_from_slice(&s("a"));
            o.extend_from_slice(&s("bc"));
            kvs.push(o);
            let mut o = s("general.alignment");
            o.extend_from_slice(&4u32.to_le_bytes());
            o.extend_from_slice(&32u32.to_le_bytes());
            kvs.push(o);
        }
        kvs.push(kv_str("general.architecture", arch));
        if let Some(n) = name {
            kvs.push(kv_str("general.name", n));
        }
        v.extend_from_slice(&(kvs.len() as u64).to_le_bytes());
        for kv in kvs {
            v.extend_from_slice(&kv);
        }
        v
    }

    #[test]
    fn gguf_headers_are_read_past_unrelated_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("m.gguf");
        fs::write(&p, gguf("qwen3", Some("Qwen3 8B"), true)).unwrap();
        let info = read_gguf_info(&p).unwrap();
        assert_eq!(
            (
                info.version,
                info.architecture.as_deref(),
                info.name.as_deref()
            ),
            (3, Some("qwen3"), Some("Qwen3 8B"))
        );
        assert!(!info.is_projector());
    }

    #[test]
    fn non_gguf_and_truncated_files_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("x.gguf");
        fs::write(&p, b"not a model at all").unwrap();
        assert!(
            read_gguf_info(&p)
                .unwrap_err()
                .to_string()
                .contains("not a valid GGUF")
        );
        fs::write(&p, b"GGUF\x03").unwrap();
        assert!(read_gguf_info(&p).is_err());
        let mut bad_version = gguf("x", None, false);
        bad_version[4] = 9;
        fs::write(&p, bad_version).unwrap();
        assert!(
            read_gguf_info(&p)
                .unwrap_err()
                .to_string()
                .contains("version")
        );
        assert!(read_gguf_info(tmp.path()).is_err(), "a directory");
        assert!(read_gguf_info(&tmp.path().join("missing.gguf")).is_err());
    }

    #[test]
    fn a_model_and_its_projector_are_checked_against_each_other() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("m.gguf");
        let proj = tmp.path().join("mmproj-m.gguf");
        let other = tmp.path().join("other.gguf");
        fs::write(&model, gguf("qwen3vl", Some("M"), false)).unwrap();
        fs::write(&proj, gguf("clip", None, false)).unwrap();
        fs::write(&other, gguf("llama", None, false)).unwrap();
        let ok = validate_local_model(&model, Some(&proj)).unwrap();
        assert_eq!(ok.mmproj.as_deref(), Some(proj.as_path()));
        assert_eq!(ok.architecture.as_deref(), Some("qwen3vl"));
        assert!(validate_local_model(&model, None).unwrap().mmproj.is_none());
        let swapped = validate_local_model(&proj, None).unwrap_err().to_string();
        assert!(swapped.contains("projector"), "{swapped}");
        let wrong = validate_local_model(&model, Some(&other))
            .unwrap_err()
            .to_string();
        assert!(wrong.contains("multimodal projector"), "{wrong}");
        let txt = tmp.path().join("m.bin");
        fs::write(&txt, gguf("llama", None, false)).unwrap();
        assert!(
            validate_local_model(&txt, None)
                .unwrap_err()
                .to_string()
                .contains(".gguf")
        );
    }

    #[test]
    fn split_models_must_be_given_as_the_first_shard_with_all_shards_present() {
        let tmp = tempfile::tempdir().unwrap();
        let s1 = tmp.path().join("big-00001-of-00003.gguf");
        let s2 = tmp.path().join("big-00002-of-00003.gguf");
        let s3 = tmp.path().join("big-00003-of-00003.gguf");
        for s in [&s1, &s2] {
            fs::write(s, gguf("llama", None, false)).unwrap();
        }
        let missing = validate_local_model(&s1, None).unwrap_err().to_string();
        assert!(missing.contains("big-00003-of-00003.gguf"), "{missing}");
        fs::write(&s3, gguf("llama", None, false)).unwrap();
        assert!(validate_local_model(&s1, None).is_ok());
        let not_first = validate_local_model(&s2, None).unwrap_err().to_string();
        assert!(not_first.contains("first shard"), "{not_first}");
    }
}
