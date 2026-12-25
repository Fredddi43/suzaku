//! The managed llama.cpp runtime: picks the right pinned `llama-server` release for this
//! platform and GPU backend, downloads and verifies it, unpacks it safely, and runs it as a child
//! process the app owns.
//!
//! Suzaku bundles no inference runtime, so this installs llama.cpp's own prebuilt `llama-server`
//! on demand (one release tag, every archive pinned by size and sha256 below) rather than
//! linking llama.cpp into the app: a runtime download keeps the installer small, lets a user
//! choose Vulkan, CUDA or CPU, and a crash in a model never takes the UI down with it.
//!
//! To move to a newer llama.cpp: pick a release tag, then replace [`PINNED_TAG`] and the rows of
//! [`ASSETS`] with the `size` and `digest` (`sha256:…`) GitHub lists for each archive.

use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use phoenix_core::{PhoenixError, Result};

use crate::llm::{block_on, http_client};
use crate::local_models::{DownloadControl, DownloadOutcome, download_file};

/// The pinned llama.cpp release.
pub const PINNED_TAG: &str = "b13171";

/// Which GPU backend to run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    /// Vulkan on Windows and Linux (any recent NVIDIA, AMD or Intel GPU; falls back to CPU),
    /// Metal on macOS.
    #[default]
    Auto,
    /// No GPU: slow, but works anywhere.
    Cpu,
    /// Vulkan explicitly.
    Vulkan,
    /// NVIDIA CUDA (Windows and Linux x64): fastest on NVIDIA, needs a current driver.
    Cuda,
    /// Apple Metal: what an Apple-silicon Mac's build uses. Only ever a resolved plan, never a
    /// choice.
    Metal,
}

impl Backend {
    pub fn label(self) -> &'static str {
        match self {
            Backend::Auto => "Auto",
            Backend::Cpu => "CPU",
            Backend::Vulkan => "Vulkan",
            Backend::Cuda => "CUDA",
            Backend::Metal => "Metal",
        }
    }
    pub fn from_label(s: &str) -> Self {
        match s {
            "cpu" | "CPU" => Backend::Cpu,
            "vulkan" | "Vulkan" => Backend::Vulkan,
            "cuda" | "CUDA" => Backend::Cuda,
            _ => Backend::Auto,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Backend::Auto => "auto",
            Backend::Cpu => "cpu",
            Backend::Vulkan => "vulkan",
            Backend::Cuda => "cuda",
            Backend::Metal => "metal",
        }
    }
}

/// One pinned release archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeAsset {
    pub name: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

impl RuntimeAsset {
    pub fn url(&self) -> String {
        format!(
            "https://github.com/ggml-org/llama.cpp/releases/download/{PINNED_TAG}/{}",
            self.name
        )
    }
}

/// The archives this version of Suzaku can install (release b13171).
pub static ASSETS: &[RuntimeAsset] = &[
    RuntimeAsset {
        name: "llama-b13171-bin-win-cpu-x64.zip",
        size: 25_741_203,
        sha256: "5d91f747a77f5418ba825ec7f6b7a51c31fdbada720a51ad6ba3c3982525fbef",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-win-vulkan-x64.zip",
        size: 39_010_051,
        sha256: "71436f810fce3195ce5f90603184cc14da31f5401c60d1624ef8c723ff74a0cd",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-win-cuda-12.4-x64.zip",
        size: 377_856_069,
        sha256: "eeb76673d161f9711eccc069628d922ed2e21447f9204908a8b51c48bf07207b",
    },
    RuntimeAsset {
        name: "cudart-llama-bin-win-cuda-12.4-x64.zip",
        size: 391_443_627,
        sha256: "8c79a9b226de4b3cacfd1f83d24f962d0773be79f1e7b75c6af4ded7e32ae1d6",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-win-cpu-arm64.zip",
        size: 13_681_975,
        sha256: "ce9979d10ef19cda45ffcec16fe32ccb390ab25b3316ddf2ccf4246cbbd12c98",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-win-vulkan-arm64.zip",
        size: 26_506_542,
        sha256: "4c2ad3b5f810514ab27c8ff7de22aa9d43df7abda6717867481056d79605c225",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-ubuntu-x64.tar.gz",
        size: 23_947_989,
        sha256: "9dfd06783e12d2d03db426fa77497f380acea847b8b3ce1c24b9d6b11b401e9b",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-ubuntu-vulkan-x64.tar.gz",
        size: 36_947_787,
        sha256: "40233e459624654c2d05cc4e43df51c3072be4ac255e3d83e69380fe1a2708b0",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-ubuntu-cuda-12.8-x64.tar.gz",
        size: 231_041_958,
        sha256: "cf3216ad10c759152cefae78fd99ed06c3463a0fbe0ca90d03acf237cf666742",
    },
    RuntimeAsset {
        name: "cudart-llama-b13171-bin-ubuntu-cuda-12.8-x64.tar.gz",
        size: 594_373_580,
        sha256: "ae71fc04fd352174d58f64280ffec8fef0b082e78abab54cf32b711581878699",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-ubuntu-arm64.tar.gz",
        size: 19_460_825,
        sha256: "3e4742f96a224d3e28f5eddb9e35dbe69927e63f9abde50fd42231038c4e237d",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-ubuntu-vulkan-arm64.tar.gz",
        size: 29_674_076,
        sha256: "ca976ee4314b0555021d4592864b46f0529731bb13defbcd88d3b035d03c139f",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-macos-arm64.tar.gz",
        size: 17_281_988,
        sha256: "2aabc6be47f7287c30c734c6af2118a765b8e1db17bde84af3a34c134561d84b",
    },
    RuntimeAsset {
        name: "llama-b13171-bin-macos-x64.tar.gz",
        size: 12_864_698,
        sha256: "bae9cd399cb4d676a85c736edbc7c0ef4e186a5be615efd0b8d17bdaaff04b86",
    },
];

fn asset(name: &str) -> Result<&'static RuntimeAsset> {
    ASSETS.iter().find(|a| a.name == name).ok_or_else(|| {
        PhoenixError::Unsupported(format!("no pinned llama.cpp archive named {name}"))
    })
}

/// What to download for a platform: the runtime archive, and for CUDA the CUDA runtime
/// libraries that unpack next to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePlan {
    pub archives: Vec<&'static RuntimeAsset>,
    /// The backend the plan resolves to (`Auto` is never returned).
    pub backend: Backend,
}

impl RuntimePlan {
    pub fn download_bytes(&self) -> u64 {
        self.archives.iter().map(|a| a.size).sum()
    }
    /// The folder name for this install under the runtimes directory.
    pub fn dir_name(&self) -> String {
        format!("{PINNED_TAG}-{}", self.backend.key())
    }
}

/// The archives for `os` (`std::env::consts::OS`) and `arch` (`consts::ARCH`) with `backend`.
pub fn plan_runtime(os: &str, arch: &str, backend: Backend) -> Result<RuntimePlan> {
    let t = PINNED_TAG;
    let unsupported = |what: &str| PhoenixError::Unsupported(what.to_string());
    let (names, resolved): (Vec<String>, Backend) = match (os, arch) {
        ("macos", "aarch64") => (
            vec![format!("llama-{t}-bin-macos-arm64.tar.gz")],
            Backend::Metal,
        ),
        ("macos", "x86_64") => (
            vec![format!("llama-{t}-bin-macos-x64.tar.gz")],
            Backend::Cpu,
        ),
        ("windows", "x86_64") => match backend {
            Backend::Cpu => (vec![format!("llama-{t}-bin-win-cpu-x64.zip")], Backend::Cpu),
            Backend::Cuda => (
                vec![
                    "llama-b13171-bin-win-cuda-12.4-x64.zip".into(),
                    "cudart-llama-bin-win-cuda-12.4-x64.zip".into(),
                ],
                Backend::Cuda,
            ),
            Backend::Auto | Backend::Vulkan | Backend::Metal => (
                vec![format!("llama-{t}-bin-win-vulkan-x64.zip")],
                Backend::Vulkan,
            ),
        },
        ("windows", "aarch64") => match backend {
            Backend::Cpu => (
                vec![format!("llama-{t}-bin-win-cpu-arm64.zip")],
                Backend::Cpu,
            ),
            Backend::Cuda => return Err(unsupported("CUDA is not available for Windows on ARM")),
            Backend::Auto | Backend::Vulkan | Backend::Metal => (
                vec![format!("llama-{t}-bin-win-vulkan-arm64.zip")],
                Backend::Vulkan,
            ),
        },
        ("linux", "x86_64") => match backend {
            Backend::Cpu => (
                vec![format!("llama-{t}-bin-ubuntu-x64.tar.gz")],
                Backend::Cpu,
            ),
            Backend::Cuda => (
                vec![
                    format!("llama-{t}-bin-ubuntu-cuda-12.8-x64.tar.gz"),
                    format!("cudart-llama-{t}-bin-ubuntu-cuda-12.8-x64.tar.gz"),
                ],
                Backend::Cuda,
            ),
            Backend::Auto | Backend::Vulkan | Backend::Metal => (
                vec![format!("llama-{t}-bin-ubuntu-vulkan-x64.tar.gz")],
                Backend::Vulkan,
            ),
        },
        ("linux", "aarch64") => match backend {
            Backend::Cpu => (
                vec![format!("llama-{t}-bin-ubuntu-arm64.tar.gz")],
                Backend::Cpu,
            ),
            Backend::Cuda => {
                return Err(unsupported("CUDA is not available for Linux on ARM here"));
            }
            Backend::Auto | Backend::Vulkan | Backend::Metal => (
                vec![format!("llama-{t}-bin-ubuntu-vulkan-arm64.tar.gz")],
                Backend::Vulkan,
            ),
        },
        _ => {
            return Err(unsupported(&format!(
                "there is no prebuilt llama.cpp for {os} on {arch}"
            )));
        }
    };
    let archives = names.iter().map(|n| asset(n)).collect::<Result<Vec<_>>>()?;
    Ok(RuntimePlan {
        archives,
        backend: resolved,
    })
}

/// The plan for the machine Suzaku is running on.
pub fn plan_for_this_machine(backend: Backend) -> Result<RuntimePlan> {
    plan_runtime(std::env::consts::OS, std::env::consts::ARCH, backend)
}

// ── Safe extraction ──────────────────────────────────────────────────────────────────────

/// Refuses an archive entry that would land outside the extraction folder: absolute paths,
/// `..` components, drive prefixes and backslash tricks.
pub fn check_entry_is_safe(entry: &str) -> Result<()> {
    let bad = |why: &str| {
        PhoenixError::InvalidInput(format!("unsafe path in the archive ({why}): {entry}"))
    };
    if entry.is_empty() || entry.contains('\0') {
        return Err(bad("empty or invalid"));
    }
    let normalized = entry.replace('\\', "/");
    if normalized.starts_with('/') || normalized.chars().nth(1) == Some(':') {
        return Err(bad("absolute"));
    }
    if Path::new(&normalized).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(bad("leaves the folder"));
    }
    Ok(())
}

/// Refuses a symlink whose target leaves the folder it is unpacked into. `entry` is the link's
/// own path inside the archive; a relative target is resolved lexically from the link's folder.
pub fn check_symlink_target(entry: &str, target: &str) -> Result<()> {
    let bad = |why: &str| {
        PhoenixError::InvalidInput(format!(
            "unsafe link in the archive ({why}): {entry} -> {target}"
        ))
    };
    let target = target.replace('\\', "/");
    if target.starts_with('/') || target.chars().nth(1) == Some(':') || target.is_empty() {
        return Err(bad("absolute or empty target"));
    }
    let entry = entry.replace('\\', "/");
    let mut depth = Path::new(&entry).parent().map_or(0, |p| {
        p.components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count()
    }) as i64;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return Err(bad("leaves the folder"));
                }
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

/// Checks the links of an archive with a verbose listing (`l…` symlink lines carry ` -> target`).
/// Hard links are refused outright: the runtime archives have none.
fn check_links(archive: &Path, entries: &[String]) -> Result<()> {
    let out = Command::new("tar")
        .arg("-tvf")
        .arg(archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            PhoenixError::Unsupported(format!("cannot run tar to unpack the runtime ({e})"))
        })?;
    if !out.status.success() {
        return Err(PhoenixError::Protocol(
            "tar could not list the archive".into(),
        ));
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        match line.chars().next() {
            Some('l') => {
                let Some((before, target)) = line.split_once(" -> ") else {
                    return Err(PhoenixError::InvalidInput(format!(
                        "a link in the archive could not be read: {line}"
                    )));
                };
                let name = entries
                    .iter()
                    .filter(|e| before.trim_end().ends_with(e.as_str()))
                    .max_by_key(|e| e.len())
                    .ok_or_else(|| {
                        PhoenixError::InvalidInput(format!(
                            "a link in the archive could not be matched: {line}"
                        ))
                    })?;
                check_symlink_target(name, target.trim())?;
            }
            Some('h') => {
                return Err(PhoenixError::InvalidInput(format!(
                    "the archive has a hard link, which is not accepted: {line}"
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Lists an archive's entries with the system `tar` (bsdtar on Windows 10+ and macOS reads zip
/// and tar.gz; GNU tar on Linux reads tar.gz).
fn list_entries(archive: &Path) -> Result<Vec<String>> {
    let out = Command::new("tar")
        .arg("-tf")
        .arg(archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            PhoenixError::Unsupported(format!("cannot run tar to unpack the runtime ({e})"))
        })?;
    if !out.status.success() {
        return Err(PhoenixError::Protocol(format!(
            "tar could not read the archive: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect())
}

/// Unpacks `archive` into `dest` after checking every entry (zip-slip guard).
pub fn extract_archive(archive: &Path, dest: &Path) -> Result<()> {
    let entries = list_entries(archive)?;
    if entries.is_empty() {
        return Err(PhoenixError::Protocol("the archive is empty".into()));
    }
    for entry in &entries {
        check_entry_is_safe(entry)?;
    }
    check_links(archive, &entries)?;
    fs::create_dir_all(dest)?;
    let out = Command::new("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            PhoenixError::Unsupported(format!("cannot run tar to unpack the runtime ({e})"))
        })?;
    if !out.status.success() {
        return Err(PhoenixError::Protocol(format!(
            "unpacking failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// The `llama-server` executable somewhere under `dir` (the archives nest it one level down).
pub fn find_server(dir: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: u32) -> Option<PathBuf> {
        let mut subdirs = Vec::new();
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if path.is_file() && (name == "llama-server" || name == "llama-server.exe") {
                return Some(path);
            }
            if path.is_dir() && depth > 0 {
                subdirs.push(path);
            }
        }
        subdirs.into_iter().find_map(|d| walk(&d, depth - 1))
    }
    walk(dir, 3)
}

/// What an install produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed(PathBuf),
    Paused,
    Cancelled,
}

/// Downloads (verified) and unpacks `plan` into `<runtimes_dir>/<plan.dir_name()>`, returning
/// the `llama-server` path. Blocks: run it on a worker thread. An install that is already
/// complete returns immediately.
pub fn install_runtime(
    plan: &RuntimePlan,
    runtimes_dir: &Path,
    control: &DownloadControl,
) -> Result<InstallOutcome> {
    let target = runtimes_dir.join(plan.dir_name());
    if let Some(server) = find_server(&target) {
        return Ok(InstallOutcome::Installed(server));
    }
    let downloads = runtimes_dir.join("downloads");
    for archive in &plan.archives {
        let file = downloads.join(archive.name);
        match download_file(&archive.url(), &file, archive.size, archive.sha256, control)? {
            DownloadOutcome::Completed(_) => {}
            DownloadOutcome::Paused => return Ok(InstallOutcome::Paused),
            DownloadOutcome::Cancelled => return Ok(InstallOutcome::Cancelled),
        }
    }
    // Unpack into a scratch folder first so a half-unpacked runtime is never picked up.
    let scratch = runtimes_dir.join(format!("{}.unpacking", plan.dir_name()));
    let _ = fs::remove_dir_all(&scratch);
    for archive in &plan.archives {
        extract_archive(&downloads.join(archive.name), &scratch)?;
    }
    if find_server(&scratch).is_none() {
        let _ = fs::remove_dir_all(&scratch);
        return Err(PhoenixError::Protocol(
            "the archive did not contain llama-server".into(),
        ));
    }
    let _ = fs::remove_dir_all(&target);
    fs::rename(&scratch, &target)?;
    for archive in &plan.archives {
        let _ = fs::remove_file(downloads.join(archive.name));
        let _ = fs::remove_file(crate::local_models::verified_marker(
            &downloads.join(archive.name),
        ));
    }
    find_server(&target)
        .map(InstallOutcome::Installed)
        .ok_or_else(|| PhoenixError::Protocol("llama-server was not found after unpacking".into()))
}

// ── Running the server ───────────────────────────────────────────────────────────────────

/// How to start `llama-server`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub server: PathBuf,
    pub model: PathBuf,
    /// The multimodal projector, for vision.
    pub mmproj: Option<PathBuf>,
    pub port: u16,
    pub ctx_size: u32,
    /// Layers to put on the GPU; a large number means all of them (ignored by a CPU build).
    pub gpu_layers: i32,
    /// The model name the server answers to.
    pub alias: String,
}

impl ServerConfig {
    pub fn new(server: PathBuf, model: PathBuf, mmproj: Option<PathBuf>, port: u16) -> Self {
        let alias = model
            .file_stem()
            .map_or_else(|| "local".to_string(), |s| s.to_string_lossy().into_owned());
        Self {
            server,
            model,
            mmproj,
            port,
            ctx_size: 8192,
            gpu_layers: 999,
            alias,
        }
    }
}

/// The command-line arguments (without the program). The server listens on loopback only.
pub fn server_args(cfg: &ServerConfig) -> Vec<String> {
    let mut args: Vec<String> = vec!["-m".into(), cfg.model.to_string_lossy().into_owned()];
    if let Some(mmproj) = &cfg.mmproj {
        args.push("--mmproj".into());
        args.push(mmproj.to_string_lossy().into_owned());
    }
    args.extend([
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        cfg.port.to_string(),
        "-c".into(),
        cfg.ctx_size.to_string(),
        "-ngl".into(),
        cfg.gpu_layers.to_string(),
        "--alias".into(),
        cfg.alias.clone(),
        "--jinja".into(),
        "--no-webui".into(),
    ]);
    args
}

/// A free loopback port.
pub fn pick_free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

/// State shared by a running server and every handle to it.
struct ServerShared {
    child: Mutex<Child>,
    /// Set by [`ServerHandle::stop`] / [`LlamaServer::stop`]: a pending `wait_ready` gives up.
    stopped: AtomicBool,
    pid_file: Option<PathBuf>,
}

impl ServerShared {
    fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Kills the process and reaps it. Idempotent. Signals through the `Child`, which std
    /// refuses to do once it has reaped the process, so a reused process id is never hit.
    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let mut child = self.child();
        let pid = child.id();
        let _ = child.kill();
        let _ = child.wait();
        if let Some(f) = &self.pid_file {
            crate::process_guard::forget_pid(f, pid);
        }
    }
}

/// Every server this process started (weakly), so a quit path that never drops the state can
/// still stop them ([`kill_all_servers`]): a leaked server would keep gigabytes of video memory.
static LIVE: Mutex<Vec<Weak<ServerShared>>> = Mutex::new(Vec::new());

/// Stops every `llama-server` this process started. Safe to call more than once.
pub fn kill_all_servers() {
    let live: Vec<Weak<ServerShared>> =
        std::mem::take(&mut *LIVE.lock().unwrap_or_else(|e| e.into_inner()));
    for server in live.into_iter().filter_map(|w| w.upgrade()) {
        server.stop();
    }
}

/// A cheap, cloneable way to stop a server from another thread, including while it is still
/// loading its model (before the owning [`LlamaServer`] is handed anywhere).
#[derive(Clone)]
pub struct ServerHandle {
    shared: Arc<ServerShared>,
}

impl ServerHandle {
    /// Kills the server. A `wait_ready` in progress returns an error.
    pub fn stop(&self) {
        self.shared.stop();
    }

    pub fn is_stopped(&self) -> bool {
        self.shared.stopped.load(Ordering::SeqCst)
    }
}

/// A running `llama-server` child. Dropping it stops the process.
pub struct LlamaServer {
    shared: Arc<ServerShared>,
    port: u16,
    alias: String,
    log: PathBuf,
}

impl fmt::Debug for LlamaServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlamaServer")
            .field("port", &self.port)
            .field("alias", &self.alias)
            .finish()
    }
}

impl LlamaServer {
    /// Starts the server, sending its output to `log`. Returns once the process is spawned; use
    /// [`Self::wait_ready`] to wait for the model to load. The child is tied to this process
    /// ([`crate::process_guard`]) and, when `pid_file` is given, remembered there so a later start
    /// can reap it if this process is killed on an OS that cannot do that itself.
    pub fn start(cfg: &ServerConfig, log: &Path, pid_file: Option<&Path>) -> Result<Self> {
        if !cfg.server.is_file() {
            return Err(PhoenixError::NotFound(format!(
                "llama-server not found at {}",
                cfg.server.display()
            )));
        }
        if !cfg.model.is_file() {
            return Err(PhoenixError::NotFound(format!(
                "model not found at {}",
                cfg.model.display()
            )));
        }
        if let Some(dir) = log.parent() {
            fs::create_dir_all(dir)?;
        }
        let out = fs::File::create(log)?;
        let err = out.try_clone()?;
        let mut command = Command::new(&cfg.server);
        command
            .args(server_args(cfg))
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err));
        // The prebuilt archives keep their shared libraries beside the executable.
        if let Some(dir) = cfg.server.parent() {
            let var = if cfg!(target_os = "macos") {
                "DYLD_LIBRARY_PATH"
            } else {
                "LD_LIBRARY_PATH"
            };
            command.env(var, dir);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let child = crate::process_guard::spawn_guarded(command)
            .map_err(|e| PhoenixError::Protocol(format!("could not start llama-server ({e})")))?;
        if let Some(f) = pid_file {
            crate::process_guard::record_pid(f, child.id());
        }
        let shared = Arc::new(ServerShared {
            child: Mutex::new(child),
            stopped: AtomicBool::new(false),
            pid_file: pid_file.map(Path::to_path_buf),
        });
        {
            let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
            live.retain(|w| w.strong_count() > 0);
            live.push(Arc::downgrade(&shared));
        }
        Ok(Self {
            shared,
            port: cfg.port,
            alias: cfg.alias.clone(),
            log: log.to_path_buf(),
        })
    }

    /// A handle that can stop this server from any thread.
    pub fn handle(&self) -> ServerHandle {
        ServerHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// The OpenAI-compatible base URL.
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// Whether the process is still running.
    pub fn is_running(&self) -> bool {
        matches!(self.shared.child().try_wait(), Ok(None))
    }

    /// Waits until `/health` answers 200 (the model is loaded). Fails when the process exits (the
    /// error carries the end of its log), when the server is stopped meanwhile (by a
    /// [`ServerHandle`]), or when `timeout` passes.
    pub fn wait_ready(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let url = format!("http://127.0.0.1:{}/health", self.port);
        loop {
            if self.shared.stopped.load(Ordering::SeqCst) {
                return Err(PhoenixError::Protocol("the server was stopped".into()));
            }
            if let Ok(Some(status)) = self.shared.child().try_wait() {
                if self.shared.stopped.load(Ordering::SeqCst) {
                    return Err(PhoenixError::Protocol("the server was stopped".into()));
                }
                return Err(PhoenixError::Protocol(format!(
                    "llama-server exited ({status}): {}",
                    log_tail(&self.log)
                )));
            }
            let ok = block_on(async {
                http_client()
                    .get(&url)
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
            });
            if ok {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(PhoenixError::Protocol(format!(
                    "llama-server did not become ready in {} s: {}",
                    timeout.as_secs(),
                    log_tail(&self.log)
                )));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Stops the process and waits for it.
    pub fn stop(&self) {
        self.shared.stop();
    }
}

impl Drop for LlamaServer {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

/// Whether a failed start's message says the port was already taken (another process won the
/// race between choosing the port and the server binding it).
pub fn is_port_conflict(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("address already in use")
        || lower.contains("couldn't bind")
        || lower.contains("could not bind")
        || lower.contains("failed to bind")
        || lower.contains("only one usage of each socket address")
}

/// The last lines of a server log, for an error message.
fn log_tail(log: &Path) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(4)..].join(" | ");
    tail.chars().take(500).collect()
}

/// Checks a `llama-server` executable by asking it for its version (a missing library or a bad
/// architecture fails here, not at first use). Returns the version line.
pub fn check_server_binary(server: &Path) -> Result<String> {
    let mut command = Command::new(server);
    command.arg("--version").stdin(Stdio::null());
    if let Some(dir) = server.parent() {
        let var = if cfg!(target_os = "macos") {
            "DYLD_LIBRARY_PATH"
        } else {
            "LD_LIBRARY_PATH"
        };
        command.env(var, dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let out = command
        .output()
        .map_err(|e| PhoenixError::Protocol(format!("cannot run {} ({e})", server.display())))?;
    // llama.cpp prints its version on stderr.
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let line = text
        .lines()
        .find(|l| l.to_ascii_lowercase().contains("version"))
        .map(str::trim);
    match (out.status.success(), line) {
        (true, Some(l)) => Ok(l.to_string()),
        (true, None) => Ok("llama-server".to_string()),
        (false, _) => Err(PhoenixError::Protocol(format!(
            "{} did not start: {}",
            server.display(),
            text.trim().chars().take(300).collect::<String>()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `kill_all_servers` is process-wide: tests that start servers take turns.
    static SERIAL: Mutex<()> = Mutex::new(());
    fn serial() -> MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn pinned_assets_are_well_formed_and_unique() {
        let mut names = std::collections::HashSet::new();
        for a in ASSETS {
            assert!(names.insert(a.name), "{}", a.name);
            assert_eq!(a.sha256.len(), 64, "{}", a.name);
            assert!(
                a.sha256.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
                "{}",
                a.name
            );
            assert!(a.size > 1_000_000, "{}", a.name);
            assert!(
                a.name.ends_with(".zip") || a.name.ends_with(".tar.gz"),
                "{}",
                a.name
            );
            assert!(
                a.url()
                    .starts_with("https://github.com/ggml-org/llama.cpp/releases/download/b13171/"),
                "{}",
                a.url()
            );
        }
    }

    #[test]
    fn every_supported_platform_and_backend_resolves_to_pinned_archives() {
        for (os, arch) in [
            ("windows", "x86_64"),
            ("windows", "aarch64"),
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("macos", "aarch64"),
            ("macos", "x86_64"),
        ] {
            for backend in [Backend::Auto, Backend::Cpu, Backend::Vulkan, Backend::Cuda] {
                match plan_runtime(os, arch, backend) {
                    Ok(plan) => {
                        assert!(!plan.archives.is_empty());
                        assert_ne!(
                            plan.backend,
                            Backend::Auto,
                            "a plan never stays Auto: {os}/{arch}"
                        );
                        let ext = if os == "windows" { ".zip" } else { ".tar.gz" };
                        assert!(
                            plan.archives.iter().all(|a| a.name.ends_with(ext)),
                            "{os}/{arch}/{backend:?}"
                        );
                    }
                    Err(PhoenixError::Unsupported(_)) => {
                        assert_eq!(backend, Backend::Cuda, "{os}/{arch}")
                    }
                    Err(e) => panic!("{os}/{arch}/{backend:?}: {e}"),
                }
            }
        }
        assert!(plan_runtime("freebsd", "x86_64", Backend::Auto).is_err());
    }

    #[test]
    fn auto_picks_vulkan_on_windows_and_linux_and_the_native_build_on_macos() {
        let name = |os, arch, b| plan_runtime(os, arch, b).unwrap().archives[0].name;
        assert_eq!(
            name("windows", "x86_64", Backend::Auto),
            "llama-b13171-bin-win-vulkan-x64.zip"
        );
        assert_eq!(
            name("linux", "x86_64", Backend::Auto),
            "llama-b13171-bin-ubuntu-vulkan-x64.tar.gz"
        );
        assert_eq!(
            name("macos", "aarch64", Backend::Auto),
            "llama-b13171-bin-macos-arm64.tar.gz"
        );
        assert_eq!(
            name("linux", "x86_64", Backend::Cpu),
            "llama-b13171-bin-ubuntu-x64.tar.gz"
        );
    }

    #[test]
    fn cuda_brings_its_runtime_libraries() {
        let plan = plan_runtime("windows", "x86_64", Backend::Cuda).unwrap();
        let names: Vec<&str> = plan.archives.iter().map(|a| a.name).collect();
        assert_eq!(
            names,
            [
                "llama-b13171-bin-win-cuda-12.4-x64.zip",
                "cudart-llama-bin-win-cuda-12.4-x64.zip"
            ]
        );
        assert_eq!(plan.backend, Backend::Cuda);
        assert!(plan.download_bytes() > 700_000_000);
        assert_eq!(plan.dir_name(), "b13171-cuda");
        assert!(plan_runtime("windows", "aarch64", Backend::Cuda).is_err());
    }

    #[test]
    fn archive_entries_that_escape_the_folder_are_refused() {
        for ok in [
            "llama-b13171/llama-server",
            "llama-server.exe",
            "llama-b13171/lib/libggml.so.0",
            "./a/b",
        ] {
            assert!(check_entry_is_safe(ok).is_ok(), "{ok}");
        }
        for bad in [
            "../evil",
            "a/../../evil",
            "/etc/passwd",
            "C:\\Windows\\x",
            "C:/x",
            "a\\..\\..\\x",
            "",
            "x\0y",
        ] {
            assert!(check_entry_is_safe(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn symlink_targets_must_stay_inside_the_unpacked_folder() {
        for ok in [
            ("llama/libllama.so", "libllama.so.0"),
            ("llama/lib/libx.so", "../libx.so.1"),
            ("a", "b/c"),
            ("llama/x", "./y"),
        ] {
            assert!(check_symlink_target(ok.0, ok.1).is_ok(), "{ok:?}");
        }
        for bad in [
            ("llama/x", "../../etc/passwd"),
            ("x", "../y"),
            ("llama/x", "/etc/passwd"),
            ("llama/x", "C:\\Windows"),
            ("llama/x", "a/../../../z"),
            ("l", ""),
        ] {
            assert!(check_symlink_target(bad.0, bad.1).is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_archive_with_an_escaping_symlink_is_refused_and_a_local_one_unpacks() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/llama");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("llama-server"), b"x").unwrap();
        fs::write(src.join("libllama.so.0"), b"x").unwrap();
        std::os::unix::fs::symlink("libllama.so.0", src.join("libllama.so")).unwrap();
        let good = tmp.path().join("good.tar.gz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&good)
                .arg("-C")
                .arg(tmp.path().join("src"))
                .arg("llama")
                .status()
                .unwrap()
                .success()
        );
        let out = tmp.path().join("out");
        extract_archive(&good, &out).unwrap();
        assert!(
            out.join("llama/libllama.so").is_symlink(),
            "the runtime's own symlinks still work"
        );

        std::os::unix::fs::symlink("../../../../etc", src.join("escape")).unwrap();
        let evil = tmp.path().join("evil.tar.gz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&evil)
                .arg("-C")
                .arg(tmp.path().join("src"))
                .arg("llama")
                .status()
                .unwrap()
                .success()
        );
        let dest = tmp.path().join("dest");
        let err = extract_archive(&evil, &dest).unwrap_err().to_string();
        assert!(err.contains("unsafe link"), "{err}");
        assert!(!dest.exists(), "nothing was unpacked");
    }

    #[cfg(unix)]
    #[test]
    fn extraction_refuses_a_zip_slip_archive_and_unpacks_a_good_one() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("llama-bX")).unwrap();
        fs::write(src.join("llama-bX/llama-server"), b"#!/bin/sh\nexit 0\n").unwrap();
        let good = tmp.path().join("good.tar.gz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&good)
                .arg("-C")
                .arg(&src)
                .arg("llama-bX")
                .status()
                .unwrap()
                .success()
        );
        let out = tmp.path().join("out");
        extract_archive(&good, &out).unwrap();
        assert_eq!(
            find_server(&out).unwrap(),
            out.join("llama-bX/llama-server")
        );

        // An entry that climbs out of the folder (GNU tar needs -P to store `..`).
        let evil_dir = tmp.path().join("a/b");
        fs::create_dir_all(&evil_dir).unwrap();
        fs::write(tmp.path().join("a/evil.txt"), b"x").unwrap();
        let evil = tmp.path().join("evil.tar");
        assert!(
            Command::new("tar")
                .current_dir(&evil_dir)
                .arg("-cPf")
                .arg(&evil)
                .arg("../evil.txt")
                .status()
                .unwrap()
                .success()
        );
        let dest = tmp.path().join("dest");
        let err = extract_archive(&evil, &dest).unwrap_err();
        assert!(err.to_string().contains("unsafe path"), "{err}");
        assert!(!tmp.path().join("dest/../evil.txt").exists() || !dest.exists());
        assert!(!dest.exists(), "nothing was unpacked");
    }

    #[test]
    fn server_arguments_bind_loopback_and_add_the_projector_only_for_vision() {
        let mut cfg = ServerConfig::new(
            PathBuf::from("/r/llama-server"),
            PathBuf::from("/m/Qwen3-8B-Q4_K_M.gguf"),
            None,
            18080,
        );
        let args = server_args(&cfg);
        assert_eq!(&args[..2], ["-m", "/m/Qwen3-8B-Q4_K_M.gguf"]);
        assert!(!args.contains(&"--mmproj".to_string()));
        let at = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .map(|i| args[i + 1].clone())
        };
        assert_eq!(
            at("--host").as_deref(),
            Some("127.0.0.1"),
            "never listens beyond this machine"
        );
        assert_eq!(at("--port").as_deref(), Some("18080"));
        assert_eq!(at("--alias").as_deref(), Some("Qwen3-8B-Q4_K_M"));
        assert_eq!(at("-c").as_deref(), Some("8192"));
        assert_eq!(at("-ngl").as_deref(), Some("999"));
        cfg.mmproj = Some(PathBuf::from("/m/mmproj-x.gguf"));
        let args = server_args(&cfg);
        let i = args.iter().position(|a| a == "--mmproj").unwrap();
        assert_eq!(args[i + 1], "/m/mmproj-x.gguf");
    }

    #[test]
    fn a_missing_server_or_model_is_reported_before_spawning() {
        let _turn = serial();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = ServerConfig::new(tmp.path().join("nope"), tmp.path().join("m.gguf"), None, 1);
        assert!(matches!(
            LlamaServer::start(&cfg, &tmp.path().join("log"), None),
            Err(PhoenixError::NotFound(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_exits_early_reports_the_end_of_its_log() {
        let _turn = serial();
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let server = tmp.path().join("llama-server");
        fs::write(
            &server,
            "#!/bin/sh\necho 'error: unable to load model' >&2\nexit 3\n",
        )
        .unwrap();
        fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
        let model = tmp.path().join("m.gguf");
        fs::write(&model, b"x").unwrap();
        let cfg = ServerConfig::new(server, model, None, pick_free_port().unwrap());
        let s = LlamaServer::start(&cfg, &tmp.path().join("logs/server.log"), None).unwrap();
        let err = s
            .wait_ready(Duration::from_secs(10))
            .unwrap_err()
            .to_string();
        assert!(err.contains("unable to load model"), "{err}");
        assert!(!s.is_running());
    }

    #[cfg(unix)]
    fn script_server(tmp: &Path, body: &str) -> ServerConfig {
        use std::os::unix::fs::PermissionsExt;
        let server = tmp.join("llama-server");
        fs::write(&server, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
        let model = tmp.join("m.gguf");
        fs::write(&model, b"x").unwrap();
        ServerConfig::new(server, model, None, pick_free_port().unwrap())
    }

    #[cfg(unix)]
    #[test]
    fn stopping_a_server_that_is_still_loading_ends_the_wait_and_the_process() {
        let _turn = serial();
        let tmp = tempfile::tempdir().unwrap();
        // Never becomes healthy: like a model that is still loading.
        let cfg = script_server(tmp.path(), "exec sleep 300");
        let server = LlamaServer::start(&cfg, &tmp.path().join("log"), None).unwrap();
        let handle = server.handle();
        let waiter = std::thread::spawn(move || {
            let started = Instant::now();
            let result = server.wait_ready(Duration::from_secs(120));
            (result, started.elapsed(), server)
        });
        std::thread::sleep(Duration::from_millis(400));
        handle.stop();
        let (result, took, server) = waiter.join().unwrap();
        assert!(result.unwrap_err().to_string().contains("was stopped"));
        assert!(
            took < Duration::from_secs(10),
            "the wait ended promptly: {took:?}"
        );
        assert!(
            handle.is_stopped() && !server.is_running(),
            "the process is gone"
        );
        handle.stop(); // idempotent
    }

    #[cfg(unix)]
    #[test]
    fn kill_all_stops_every_live_server_and_skips_ones_already_gone() {
        let _turn = serial();
        let tmp = tempfile::tempdir().unwrap();
        let alive = LlamaServer::start(
            &script_server(tmp.path(), "exec sleep 300"),
            &tmp.path().join("a"),
            None,
        )
        .unwrap();
        let dir2 = tmp.path().join("two");
        fs::create_dir_all(&dir2).unwrap();
        let gone =
            LlamaServer::start(&script_server(&dir2, "exit 0"), &dir2.join("log"), None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while gone.is_running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20)); // reaps the exited child via try_wait
        }
        assert!(!gone.is_running());
        kill_all_servers();
        assert!(!alive.is_running(), "a live server was stopped");
        assert!(alive.handle().is_stopped());
    }

    #[test]
    fn port_conflicts_are_recognised_in_a_server_log() {
        assert!(is_port_conflict(
            "error: couldn't bind HTTP server socket, hostname: 127.0.0.1, port: 8080"
        ));
        assert!(is_port_conflict("bind: Address already in use"));
        assert!(!is_port_conflict("error: unable to load model"));
    }

    #[test]
    fn the_free_port_is_usable() {
        // Another parallel test thread can claim the ephemeral port between `pick_free_port`
        // dropping its listener and `bind` below, so retry `AddrInUse` a few times.
        for attempt in 0..5 {
            let p = pick_free_port().unwrap();
            assert!(p > 0);
            match std::net::TcpListener::bind(("127.0.0.1", p)) {
                Ok(_) => return,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt < 4 => continue,
                Err(e) => panic!("could not bind picked port {p}: {e}"),
            }
        }
    }
}
