//! On-device native OS OCR engines for extracting visible text from still images.
//!
//! All recognition runs 100% locally on the host device without sending image data to any
//! external service:
//! - **macOS**: Apple Vision (`VNRecognizeTextRequest` + `VNImageRequestHandler`), supporting
//!   Latin and CJK scripts with language correction and automatic language detection.
//! - **Windows**: `Windows.Media.Ocr` (`OcrEngine::TryCreateFromUserProfileLanguages`).
//! - **Linux / other Unix**: optional local `tesseract` CLI adapter; degrades cleanly when
//!   `tesseract` is not installed.

#[cfg(any(windows, test))]
use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use phoenix_core::{ItemId, Locale};
use serde::{Deserialize, Serialize};

use crate::scheduler::{BackfillJob, BackfillPriority, BackfillQueue};

/// Canonical model identifier used for OCR jobs in [`BackfillQueue`].
pub const OCR_MODEL_ID: &str = "native-ocr";

/// Maximum number of Tesseract language packs combined in automatic mode so systems with
/// `tesseract-ocr-all` stay fast and within memory limits.
pub const MAX_AUTO_TESSERACT_LANGS: usize = 4;

const TESSERACT_LIST_LANGS_TIMEOUT: Duration = Duration::from_secs(5);
const TESSERACT_LIST_LANGS_OUTPUT_LIMIT: u64 = 256 * 1024;
const TESSERACT_OCR_OUTPUT_LIMIT: u64 = 1024 * 1024;

/// Language pack detection and selection snapshot for configurable CLI OCR engines (Linux Tesseract).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrLanguageInfo {
    /// Usable traineddata packs detected on the host (`osd`, `equ`, `snum` excluded).
    pub installed: Vec<String>,
    /// Packs actively passed to Tesseract via `-l` (joined with `+`).
    pub active: Vec<String>,
    /// User-configured packs that are not currently installed on the host.
    pub missing: Vec<String>,
    /// `true` when automatic selection is active (either no user selection was configured, or
    /// every selected pack was uninstalled and we fell back to automatic detection).
    pub auto_mode: bool,
}

/// Availability of the host platform's local OCR engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OcrAvailability {
    /// Local OCR engine is ready to extract text.
    Available { engine_id: String, label: String },
    /// No local OCR engine is installed or usable on this host.
    Unavailable { reason: String, setup_hint: String },
}

impl OcrAvailability {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }

    pub fn engine_id(&self) -> &str {
        match self {
            Self::Available { engine_id, .. } => engine_id.as_str(),
            Self::Unavailable { .. } => "unavailable",
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Available { label, .. } => label.as_str(),
            Self::Unavailable { reason, .. } => reason.as_str(),
        }
    }

    pub fn setup_hint(&self) -> Option<&str> {
        match self {
            Self::Available { .. } => None,
            Self::Unavailable { setup_hint, .. } => Some(setup_hint.as_str()),
        }
    }
}

/// Result of an OCR recognition attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrError {
    /// Temporary failure (e.g. file busy, transient OS/process failure) — eligible for retry.
    Transient(String),
    /// Image cannot be decoded or is unsupported by the OCR engine — record negative marker.
    Unsupported(String),
    /// OCR engine is not available on this host.
    Unavailable(String),
}

impl std::fmt::Display for OcrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(msg) => write!(f, "transient OCR error: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported image for OCR: {msg}"),
            Self::Unavailable(msg) => write!(f, "OCR engine unavailable: {msg}"),
        }
    }
}

impl std::error::Error for OcrError {}

/// Pluggable local OCR engine abstraction (native OS engine in production, mockable in tests).
pub trait OcrEngine: Send + Sync {
    /// Stable identifier persisted in `item_ocr.engine` (e.g. `"apple-vision"`, `"windows-ocr"`, `"tesseract"`).
    fn engine_id(&self) -> &str;

    /// Reports whether the engine is ready on this machine.
    fn availability(&self) -> OcrAvailability;

    /// Extracts visible text from `image_path` on disk. Returns empty string when no text is found.
    fn extract_text(&self, image_path: &Path) -> std::result::Result<String, OcrError>;

    /// Returns detected and active language pack info when the engine supports configurable packs
    /// (Linux Tesseract). Returns `None` for OS-managed engines (macOS Apple Vision, Windows OCR).
    fn language_info(&self) -> Option<OcrLanguageInfo> {
        None
    }

    /// Updates user-configured language pack codes (empty = automatic mode) and active UI locale.
    fn set_language_preferences(&self, _preferred: &[String], _ui_locale: Locale) {}
}

/// Enqueues an OCR extraction job for `item_id` into `queue` with the given [`BackfillPriority`].
pub fn enqueue_ocr_job(queue: &mut BackfillQueue, item_id: ItemId, priority: BackfillPriority) {
    queue.push(BackfillJob {
        item_id,
        priority,
        model_id: OCR_MODEL_ID.to_string(),
    });
}

/// Normalizes recognized OCR output (trimming trailing spaces per line and outer whitespace).
pub fn normalize_ocr_text(raw: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    lines.join("\n")
}

/// Platform-native OCR engine for the current OS.
#[derive(Debug, Default, Clone)]
pub struct NativeOcrEngine {
    #[cfg(not(any(target_os = "macos", windows)))]
    tesseract: TesseractCliEngine,
}

impl NativeOcrEngine {
    pub fn new() -> Self {
        Self::default()
    }
}

impl OcrEngine for NativeOcrEngine {
    fn engine_id(&self) -> &str {
        #[cfg(target_os = "macos")]
        {
            "apple-vision"
        }
        #[cfg(windows)]
        {
            "windows-ocr"
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            self.tesseract.engine_id()
        }
    }

    fn availability(&self) -> OcrAvailability {
        #[cfg(target_os = "macos")]
        {
            OcrAvailability::Available {
                engine_id: "apple-vision".to_string(),
                label: "Apple Vision (on-device)".to_string(),
            }
        }
        #[cfg(windows)]
        {
            windows_ocr::check_availability()
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            self.tesseract.availability()
        }
    }

    fn extract_text(&self, image_path: &Path) -> std::result::Result<String, OcrError> {
        if !image_path.is_file() {
            return Err(OcrError::Transient(format!(
                "image file not accessible: {}",
                image_path.display()
            )));
        }
        #[cfg(target_os = "macos")]
        {
            apple_vision::recognize_text(image_path)
        }
        #[cfg(windows)]
        {
            windows_ocr::recognize_text(image_path)
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            self.tesseract.extract_text(image_path)
        }
    }

    fn language_info(&self) -> Option<OcrLanguageInfo> {
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            self.tesseract.language_info()
        }
        #[cfg(any(target_os = "macos", windows))]
        {
            None
        }
    }

    fn set_language_preferences(&self, preferred: &[String], ui_locale: Locale) {
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            self.tesseract
                .set_language_preferences(preferred, ui_locale);
        }
        #[cfg(any(target_os = "macos", windows))]
        {
            let _ = (preferred, ui_locale);
        }
    }
}

#[derive(Clone)]
enum BinarySource {
    /// Auto-detects `tesseract` on `PATH` using a positive-only process cache.
    Auto,
    /// Uses an explicit path (or `None` to force unavailable), isolated from global cache.
    Fixed(Option<PathBuf>),
    /// Test-only positive-only probe with isolated cache.
    #[cfg(all(test, unix))]
    Probe {
        cache: Arc<Mutex<Option<PathBuf>>>,
        probe: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    },
}

impl std::fmt::Debug for BinarySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => f.write_str("Auto"),
            Self::Fixed(p) => f.debug_tuple("Fixed").field(p).finish(),
            #[cfg(all(test, unix))]
            Self::Probe { .. } => f.write_str("Probe"),
        }
    }
}

#[derive(Debug, Clone)]
struct TesseractConfig {
    preferred_languages: Vec<String>,
    ui_locale: Locale,
}

impl Default for TesseractConfig {
    fn default() -> Self {
        Self {
            preferred_languages: Vec::new(),
            ui_locale: Locale::System,
        }
    }
}

type InstalledLangsCache = Arc<RwLock<Option<(PathBuf, Vec<String>)>>>;

/// Optional local `tesseract` CLI adapter (used on Linux and also testable on any Unix host).
#[derive(Debug, Clone)]
pub struct TesseractCliEngine {
    source: BinarySource,
    config: Arc<RwLock<TesseractConfig>>,
    cached_installed: InstalledLangsCache,
}

impl Default for TesseractCliEngine {
    fn default() -> Self {
        Self {
            source: BinarySource::Auto,
            config: Arc::new(RwLock::new(TesseractConfig::default())),
            cached_installed: Arc::new(RwLock::new(None)),
        }
    }
}

impl TesseractCliEngine {
    /// Creates an adapter targeting a specific executable path (useful for tests or custom installs).
    pub fn with_binary(path: Option<PathBuf>) -> Self {
        Self {
            source: BinarySource::Fixed(path),
            config: Arc::new(RwLock::new(TesseractConfig::default())),
            cached_installed: Arc::new(RwLock::new(None)),
        }
    }

    #[cfg(all(test, unix))]
    fn with_probe(probe: impl Fn() -> Option<PathBuf> + Send + Sync + 'static) -> Self {
        Self {
            source: BinarySource::Probe {
                cache: Arc::new(Mutex::new(None)),
                probe: Arc::new(probe),
            },
            config: Arc::new(RwLock::new(TesseractConfig::default())),
            cached_installed: Arc::new(RwLock::new(None)),
        }
    }

    fn resolve_binary(&self) -> Option<PathBuf> {
        match &self.source {
            BinarySource::Auto => {
                static DETECTED: Mutex<Option<PathBuf>> = Mutex::new(None);
                cached_tesseract_binary_with(&DETECTED, detect_tesseract_binary)
            }
            BinarySource::Fixed(path) => path.as_ref().filter(|p| is_executable_file(p)).cloned(),
            #[cfg(all(test, unix))]
            BinarySource::Probe { cache, probe } => cached_tesseract_binary_with(cache, || probe()),
        }
    }

    fn clear_binary_cache(&self) {
        #[cfg(all(test, unix))]
        if let BinarySource::Probe { cache, .. } = &self.source {
            *cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        *self
            .cached_installed
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn refresh_installed_langs(&self, binary: &Path) -> Result<Vec<String>, OcrError> {
        let installed = probe_tesseract_languages(binary, TESSERACT_LIST_LANGS_TIMEOUT)?;
        *self
            .cached_installed
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some((binary.to_path_buf(), installed.clone()));
        Ok(installed)
    }

    fn installed_langs_cached_or_probe(&self, binary: &Path) -> Result<Vec<String>, OcrError> {
        if let Some((cached_bin, langs)) = self
            .cached_installed
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && cached_bin == binary
        {
            return Ok(langs.clone());
        }
        self.refresh_installed_langs(binary)
    }

    fn compute_language_info(&self, installed: &[String]) -> OcrLanguageInfo {
        let cfg = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        select_tesseract_languages(
            installed,
            &cfg.preferred_languages,
            cfg.ui_locale,
            MAX_AUTO_TESSERACT_LANGS,
        )
    }

    fn missing_binary_availability() -> OcrAvailability {
        OcrAvailability::Unavailable {
            reason: "No local OCR engine detected".to_string(),
            setup_hint: "Install Tesseract OCR and language packs (for example: sudo apt install tesseract-ocr tesseract-ocr-eng, plus packs like tesseract-ocr-jpn for other languages). Suzaku detects Tesseract automatically without a restart.".to_string(),
        }
    }

    fn missing_langs_availability() -> OcrAvailability {
        OcrAvailability::Unavailable {
            reason: "Tesseract OCR has no usable language packs installed".to_string(),
            setup_hint: "Install at least one Tesseract language pack (for example: sudo apt install tesseract-ocr-eng or tesseract-ocr-jpn). Suzaku detects newly installed packs automatically.".to_string(),
        }
    }
}

impl OcrEngine for TesseractCliEngine {
    fn engine_id(&self) -> &str {
        "tesseract"
    }

    fn availability(&self) -> OcrAvailability {
        let Some(binary) = self.resolve_binary() else {
            self.clear_binary_cache();
            return Self::missing_binary_availability();
        };
        let installed = match self.refresh_installed_langs(&binary) {
            Ok(langs) => langs,
            Err(OcrError::Unavailable(_)) => {
                self.clear_binary_cache();
                return Self::missing_binary_availability();
            }
            Err(OcrError::Transient(msg)) => {
                return OcrAvailability::Unavailable {
                    reason: format!("Tesseract language check failed: {msg}"),
                    setup_hint: "Tesseract did not respond while listing language packs. Try again or verify your local tesseract installation.".to_string(),
                };
            }
            Err(_) => Vec::new(),
        };
        if installed.is_empty() {
            return Self::missing_langs_availability();
        }
        let info = self.compute_language_info(&installed);
        let label = if info.active.is_empty() {
            "Tesseract OCR (local CLI)".to_string()
        } else {
            format!("Tesseract OCR ({})", info.active.join("+"))
        };
        OcrAvailability::Available {
            engine_id: "tesseract".to_string(),
            label,
        }
    }

    fn extract_text(&self, image_path: &Path) -> std::result::Result<String, OcrError> {
        let Some(binary) = self.resolve_binary() else {
            return Err(OcrError::Unavailable(
                "tesseract binary is not installed".to_string(),
            ));
        };
        if !image_path.is_file() {
            return Err(OcrError::Transient(format!(
                "image file not accessible: {}",
                image_path.display()
            )));
        }
        let installed = match self.installed_langs_cached_or_probe(&binary) {
            Ok(langs) => langs,
            Err(OcrError::Unavailable(msg)) => {
                self.clear_binary_cache();
                return Err(OcrError::Unavailable(msg));
            }
            Err(err) => return Err(err),
        };
        if installed.is_empty() {
            return Err(OcrError::Unavailable(
                "tesseract has no usable language packs installed".to_string(),
            ));
        }
        let info = self.compute_language_info(&installed);
        let langs_arg = info.active.join("+");
        let output = match run_tesseract(
            &binary,
            image_path,
            Some(&langs_arg),
            Duration::from_secs(60),
        ) {
            Ok(out) => out,
            Err(OcrError::Unavailable(msg)) => {
                self.clear_binary_cache();
                return Err(OcrError::Unavailable(msg));
            }
            Err(err) => return Err(err),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let lower = stderr.to_ascii_lowercase();
            if lower.contains("error opening data file")
                || lower.contains("failed loading language")
            {
                *self
                    .cached_installed
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = None;
            }
            if lower.contains("unsupported")
                || lower.contains("cannot read")
                || lower.contains("pix")
                || lower.contains("corrupt")
            {
                return Err(OcrError::Unsupported(stderr));
            }
            return Err(OcrError::Transient(if stderr.is_empty() {
                format!("tesseract exited with status {}", output.status)
            } else {
                stderr
            }));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(normalize_ocr_text(&stdout))
    }

    fn language_info(&self) -> Option<OcrLanguageInfo> {
        let binary = self.resolve_binary()?;
        let installed = self.installed_langs_cached_or_probe(&binary).ok()?;
        Some(self.compute_language_info(&installed))
    }

    fn set_language_preferences(&self, preferred: &[String], ui_locale: Locale) {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.preferred_languages = preferred
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        cfg.ui_locale = ui_locale;
    }
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    unsafe extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    const SIGKILL: std::ffi::c_int = 9;
    if let Ok(pgid) = std::ffi::c_int::try_from(pid)
        && pgid > 0
    {
        // SAFETY: `kill(-pgid, SIGKILL)` terminates the child's process group created via
        // `CommandExt::process_group(0)`. `SIGKILL` is 9 across Unix platforms.
        unsafe {
            let _ = kill(-pgid, SIGKILL);
        }
    }
}

fn terminate_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

fn run_bounded_command(
    binary: &Path,
    args: &[&OsStr],
    timeout: Duration,
    output_limit: u64,
    timeout_msg: &str,
) -> Result<Output, OcrError> {
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::time::Instant;

    const PIPE_CLEANUP_GRACE: Duration = Duration::from_millis(150);

    let mut command = std::process::Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            OcrError::Unavailable(format!("tesseract executable not found: {e}"))
        } else {
            OcrError::Transient(format!("failed to spawn tesseract: {e}"))
        }
    })?;
    #[cfg(unix)]
    let child_pid = child.id();

    let limit = usize::try_from(output_limit).unwrap_or(usize::MAX);
    let overflow = Arc::new(AtomicBool::new(false));
    fn drain_pipe<R: Read + Send + 'static>(
        pipe: Option<R>,
        limit: usize,
        overflow: Arc<AtomicBool>,
    ) -> Receiver<std::io::Result<Vec<u8>>> {
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let result = (|| {
                let Some(mut pipe) = pipe else {
                    return Ok(out);
                };
                let mut chunk = [0u8; 16 * 1024];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            let remaining = limit.saturating_sub(out.len());
                            if remaining > 0 {
                                out.extend_from_slice(&chunk[..read.min(remaining)]);
                            }
                            if read > remaining {
                                overflow.store(true, Ordering::Release);
                                break;
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(err) => return Err(err),
                    }
                }
                Ok(out)
            })();
            let _ = tx.send(result);
        });
        rx
    }

    let stdout_rx = drain_pipe(child.stdout.take(), limit, Arc::clone(&overflow));
    let stderr_rx = drain_pipe(child.stderr.take(), limit, Arc::clone(&overflow));
    let deadline = Instant::now() + timeout;

    enum Stop {
        Exited(std::process::ExitStatus),
        TimedOut,
        Overflow,
        Failed(std::io::Error),
    }

    let stop = loop {
        if overflow.load(Ordering::Acquire) {
            break Stop::Overflow;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if overflow.load(Ordering::Acquire) {
                    break Stop::Overflow;
                }
                break Stop::Exited(status);
            }
            Ok(None) => {}
            Err(err) => break Stop::Failed(err),
        }
        if Instant::now() >= deadline {
            break Stop::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(5));
    };

    if !matches!(stop, Stop::Exited(_)) {
        terminate_child_tree(&mut child);
        // Bound pipe-thread collection so a surviving grandchild holding a descriptor open can
        // never hang the caller; detached threads exit once the pipe closes.
        let grace_deadline = Instant::now() + PIPE_CLEANUP_GRACE;
        let _ = stdout_rx.recv_timeout(grace_deadline.saturating_duration_since(Instant::now()));
        let _ = stderr_rx.recv_timeout(grace_deadline.saturating_duration_since(Instant::now()));
        if overflow.load(Ordering::Acquire) || matches!(stop, Stop::Overflow) {
            return Err(OcrError::Transient("OCR output exceeded limit".into()));
        }
        return match stop {
            Stop::TimedOut => Err(OcrError::Transient(timeout_msg.into())),
            Stop::Overflow => Err(OcrError::Transient("OCR output exceeded limit".into())),
            Stop::Failed(e) => Err(OcrError::Transient(e.to_string())),
            Stop::Exited(_) => unreachable!(),
        };
    }

    let status = match stop {
        Stop::Exited(status) => status,
        _ => unreachable!(),
    };
    let collect_deadline = deadline.max(Instant::now() + PIPE_CLEANUP_GRACE);
    let recv_bounded =
        |rx: Receiver<std::io::Result<Vec<u8>>>, label: &str| -> Result<Vec<u8>, OcrError> {
            match rx.recv_timeout(collect_deadline.saturating_duration_since(Instant::now())) {
                Ok(Ok(bytes)) => Ok(bytes),
                Ok(Err(e)) => Err(OcrError::Transient(e.to_string())),
                Err(RecvTimeoutError::Timeout) => {
                    #[cfg(unix)]
                    kill_process_group(child_pid);
                    Err(OcrError::Transient(timeout_msg.into()))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    Err(OcrError::Transient(format!("OCR {label} reader exited")))
                }
            }
        };
    let stdout = recv_bounded(stdout_rx, "stdout")?;
    let stderr = recv_bounded(stderr_rx, "stderr")?;

    if overflow.load(Ordering::Acquire) {
        return Err(OcrError::Transient("OCR output exceeded limit".into()));
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

// A corrupt image must not stall the library's only recognition worker or
// exhaust its memory. Drain both pipes concurrently and reap the child on error.
fn run_tesseract(
    binary: &Path,
    path: &Path,
    langs: Option<&str>,
    timeout: Duration,
) -> Result<Output, OcrError> {
    let mut args: Vec<&OsStr> = Vec::with_capacity(6);
    args.push(path.as_os_str());
    args.push(OsStr::new("stdout"));
    if let Some(langs) = langs.filter(|l| !l.is_empty()) {
        args.push(OsStr::new("-l"));
        args.push(OsStr::new(langs));
    }
    args.push(OsStr::new("--psm"));
    args.push(OsStr::new("3"));
    run_bounded_command(
        binary,
        &args,
        timeout,
        TESSERACT_OCR_OUTPUT_LIMIT,
        "Tesseract timed out",
    )
}

fn probe_tesseract_languages(binary: &Path, timeout: Duration) -> Result<Vec<String>, OcrError> {
    let args = [OsStr::new("--list-langs")];
    let output = run_bounded_command(
        binary,
        &args,
        timeout,
        TESSERACT_LIST_LANGS_OUTPUT_LIMIT,
        "Tesseract --list-langs timed out",
    )?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut combined = String::with_capacity(stdout.len() + stderr.len() + 1);
    combined.push_str(&stdout);
    combined.push('\n');
    combined.push_str(&stderr);
    Ok(parse_tesseract_list_langs(&combined))
}

fn is_valid_tesseract_lang_code(token: &str) -> bool {
    !token.is_empty()
        && !token.starts_with('-')
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/'))
}

fn is_utility_tesseract_pack(code: &str) -> bool {
    matches!(code.to_ascii_lowercase().as_str(), "osd" | "equ" | "snum")
}

/// Parses `tesseract --list-langs` output, stripping header lines and utility packs (`osd`, `equ`, `snum`).
pub fn parse_tesseract_list_langs(raw: &str) -> Vec<String> {
    let mut langs = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("list of available languages")
            || trimmed.contains(':')
            || trimmed.chars().any(char::is_whitespace)
        {
            continue;
        }
        if !is_valid_tesseract_lang_code(trimmed) || is_utility_tesseract_pack(trimmed) {
            continue;
        }
        langs.push(trimmed.to_string());
    }
    langs.sort();
    langs.dedup();
    langs
}

/// Maps a Suzaku UI [`Locale`] to its corresponding Tesseract traineddata code.
pub fn locale_to_tesseract_lang(locale: Locale) -> &'static str {
    match locale.resolve() {
        Locale::En | Locale::System => "eng",
        Locale::ZhHans => "chi_sim",
        Locale::ZhHant => "chi_tra",
        Locale::Ja => "jpn",
        Locale::Ko => "kor",
        Locale::Es => "spa",
        Locale::De => "deu",
        Locale::Fr => "fra",
        Locale::PtBr => "por",
        Locale::Ru => "rus",
        Locale::It => "ita",
    }
}

/// Builds a deterministic active Tesseract language selection from installed packs, optional user
/// preferences, and the active UI/system locale, capping automatic mode at `max_auto` packs.
pub fn select_tesseract_languages(
    installed: &[String],
    preferred: &[String],
    ui_locale: Locale,
    max_auto: usize,
) -> OcrLanguageInfo {
    let mut normalized_installed = installed.to_vec();
    normalized_installed.sort();
    normalized_installed.dedup();

    let mut clean_preferred: Vec<String> = Vec::new();
    for raw in preferred {
        let trimmed = raw.trim();
        if trimmed.is_empty() || is_utility_tesseract_pack(trimmed) {
            continue;
        }
        if !clean_preferred.iter().any(|p| p == trimmed) {
            clean_preferred.push(trimmed.to_string());
        }
    }

    let mut missing = Vec::new();
    if !clean_preferred.is_empty() {
        let mut active = Vec::new();
        for code in clean_preferred {
            if normalized_installed.iter().any(|inst| inst == &code) {
                active.push(code);
            } else {
                missing.push(code);
            }
        }
        if !active.is_empty() {
            return OcrLanguageInfo {
                installed: normalized_installed,
                active,
                missing,
                auto_mode: false,
            };
        }
    }

    let cap = max_auto.max(1);
    let mut active = Vec::new();
    let push_if_installed = |code: &str, out: &mut Vec<String>| {
        if out.len() < cap
            && normalized_installed.iter().any(|inst| inst == code)
            && !out.iter().any(|existing| existing == code)
        {
            out.push(code.to_string());
        }
    };

    let locale_lang = locale_to_tesseract_lang(ui_locale);
    push_if_installed(locale_lang, &mut active);
    push_if_installed("eng", &mut active);

    // Prefer standard horizontal packs before vertical/script packs when filling remaining slots.
    for code in &normalized_installed {
        if active.len() >= cap {
            break;
        }
        if !code.ends_with("_vert")
            && !code.starts_with("script/")
            && !active.iter().any(|existing| existing == code)
        {
            active.push(code.clone());
        }
    }
    for code in &normalized_installed {
        if active.len() >= cap {
            break;
        }
        if !active.iter().any(|existing| existing == code) {
            active.push(code.clone());
        }
    }

    OcrLanguageInfo {
        installed: normalized_installed,
        active,
        missing,
        auto_mode: true,
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn cached_tesseract_binary_with(
    cache: &Mutex<Option<PathBuf>>,
    probe: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref() {
            if is_executable_file(cached) {
                return Some(cached.clone());
            }
            *guard = None;
        }
    }
    let found = probe().filter(|p| is_executable_file(p));
    if let Some(ref path) = found {
        *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
    }
    found
}

fn detect_tesseract_binary_in_paths(path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    let bin_name = format!("tesseract{}", std::env::consts::EXE_SUFFIX);
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(&bin_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn detect_tesseract_binary() -> Option<PathBuf> {
    detect_tesseract_binary_in_paths(std::env::var_os("PATH").as_deref())
}

// ── macOS: Apple Vision (`VNRecognizeTextRequest`) ──────────────────────────────────────────

#[cfg(target_os = "macos")]
mod apple_vision {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::path::Path;

    use super::{OcrError, normalize_ocr_text};

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "Vision", kind = "framework")]
    unsafe extern "C" {}

    fn sel(name: &[u8]) -> *mut c_void {
        // SAFETY: all selector strings passed by this module are static NUL-terminated ASCII.
        unsafe { sel_registerName(name.as_ptr().cast()) }
    }

    fn cls(name: &[u8]) -> Option<*mut c_void> {
        // SAFETY: all class names passed by this module are static NUL-terminated ASCII.
        let ptr = unsafe { objc_getClass(name.as_ptr().cast()) };
        (!ptr.is_null()).then_some(ptr)
    }

    unsafe fn msg_send_0(obj: *mut c_void, s: *mut c_void) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s) }
    }

    unsafe fn msg_send_1_ptr(obj: *mut c_void, s: *mut c_void, a1: *mut c_void) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s, a1) }
    }

    unsafe fn msg_send_1_cstr(obj: *mut c_void, s: *mut c_void, a1: *const c_char) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s, a1) }
    }

    unsafe fn msg_send_2_ptr(
        obj: *mut c_void,
        s: *mut c_void,
        a1: *mut c_void,
        a2: *mut c_void,
    ) -> *mut c_void {
        let f: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut c_void,
        ) -> *mut c_void = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s, a1, a2) }
    }

    unsafe fn msg_send_void_isize(obj: *mut c_void, s: *mut c_void, a1: isize) {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s, a1) };
    }

    unsafe fn msg_send_void_bool(obj: *mut c_void, s: *mut c_void, a1: i8) {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, i8) =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s, a1) };
    }

    unsafe fn msg_send_void_0(obj: *mut c_void, s: *mut c_void) {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s) };
    }

    unsafe fn msg_send_bool_sel(obj: *mut c_void, s: *mut c_void, target: *mut c_void) -> bool {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i8 =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s, target) != 0 }
    }

    unsafe fn msg_send_perform(
        obj: *mut c_void,
        s: *mut c_void,
        reqs: *mut c_void,
        err: *mut *mut c_void,
    ) -> bool {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut *mut c_void) -> i8 =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s, reqs, err) != 0 }
    }

    unsafe fn msg_send_usize_0(obj: *mut c_void, s: *mut c_void) -> usize {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s) }
    }

    unsafe fn msg_send_1_usize(obj: *mut c_void, s: *mut c_void, a1: usize) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s, a1) }
    }

    unsafe fn msg_send_cstr_0(obj: *mut c_void, s: *mut c_void) -> *const c_char {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s) }
    }

    pub fn recognize_text(path: &Path) -> std::result::Result<String, OcrError> {
        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| OcrError::Unsupported("path contains interior NUL byte".to_string()))?;

        // SAFETY: All Objective-C calls execute inside an autorelease pool with null checks
        // and retain/release balance on explicitly allocated objects.
        unsafe {
            let pool = objc_autoreleasePoolPush();
            let result = recognize_text_in_pool(&c_path);
            objc_autoreleasePoolPop(pool);
            result
        }
    }

    unsafe fn recognize_text_in_pool(c_path: &CString) -> std::result::Result<String, OcrError> {
        let ns_string_cls =
            cls(b"NSString\0").ok_or_else(|| OcrError::Unavailable("NSString missing".into()))?;
        let ns_url_cls =
            cls(b"NSURL\0").ok_or_else(|| OcrError::Unavailable("NSURL missing".into()))?;
        let ns_dict_cls = cls(b"NSDictionary\0")
            .ok_or_else(|| OcrError::Unavailable("NSDictionary missing".into()))?;
        let ns_array_cls =
            cls(b"NSArray\0").ok_or_else(|| OcrError::Unavailable("NSArray missing".into()))?;
        let handler_cls = cls(b"VNImageRequestHandler\0")
            .ok_or_else(|| OcrError::Unavailable("Apple Vision framework unavailable".into()))?;
        let request_cls = cls(b"VNRecognizeTextRequest\0")
            .ok_or_else(|| OcrError::Unavailable("VNRecognizeTextRequest unavailable".into()))?;

        let ns_path = unsafe {
            msg_send_1_cstr(
                ns_string_cls,
                sel(b"stringWithUTF8String:\0"),
                c_path.as_ptr(),
            )
        };
        if ns_path.is_null() {
            return Err(OcrError::Unsupported("invalid UTF-8 image path".into()));
        }
        let url = unsafe { msg_send_1_ptr(ns_url_cls, sel(b"fileURLWithPath:\0"), ns_path) };
        if url.is_null() {
            return Err(OcrError::Unsupported(
                "could not build file URL for image".into(),
            ));
        }
        let empty_dict = unsafe { msg_send_0(ns_dict_cls, sel(b"dictionary\0")) };

        let handler_alloc = unsafe { msg_send_0(handler_cls, sel(b"alloc\0")) };
        let handler = unsafe {
            msg_send_2_ptr(
                handler_alloc,
                sel(b"initWithURL:options:\0"),
                url,
                empty_dict,
            )
        };
        if handler.is_null() {
            return Err(OcrError::Unsupported(
                "VNImageRequestHandler failed to open image".into(),
            ));
        }

        let request_alloc = unsafe { msg_send_0(request_cls, sel(b"alloc\0")) };
        let request = unsafe { msg_send_0(request_alloc, sel(b"init\0")) };
        if request.is_null() {
            unsafe { msg_send_void_0(handler, sel(b"release\0")) };
            return Err(OcrError::Unavailable(
                "failed to initialize VNRecognizeTextRequest".into(),
            ));
        }

        // VNRequestTextRecognitionLevelAccurate = 0 (required for CJK + accurate Latin).
        unsafe {
            msg_send_void_isize(request, sel(b"setRecognitionLevel:\0"), 0);
            msg_send_void_bool(request, sel(b"setUsesLanguageCorrection:\0"), 1);
            let auto_lang_sel = sel(b"setAutomaticallyDetectsLanguage:\0");
            if msg_send_bool_sel(request, sel(b"respondsToSelector:\0"), auto_lang_sel) {
                msg_send_void_bool(request, auto_lang_sel, 1);
            }
        }

        let requests = unsafe { msg_send_1_ptr(ns_array_cls, sel(b"arrayWithObject:\0"), request) };
        let mut ns_error: *mut c_void = std::ptr::null_mut();
        let ok = unsafe {
            msg_send_perform(
                handler,
                sel(b"performRequests:error:\0"),
                requests,
                &mut ns_error,
            )
        };

        let out = if !ok {
            let msg = if !ns_error.is_null() {
                let desc = unsafe { msg_send_0(ns_error, sel(b"localizedDescription\0")) };
                let utf8 = if !desc.is_null() {
                    unsafe { msg_send_cstr_0(desc, sel(b"UTF8String\0")) }
                } else {
                    std::ptr::null()
                };
                if !utf8.is_null() {
                    unsafe { CStr::from_ptr(utf8).to_string_lossy().into_owned() }
                } else {
                    "Apple Vision text recognition failed".to_string()
                }
            } else {
                "Apple Vision text recognition failed".to_string()
            };
            Err(OcrError::Unsupported(msg))
        } else {
            let results = unsafe { msg_send_0(request, sel(b"results\0")) };
            let mut lines = Vec::new();
            if !results.is_null() {
                let count = unsafe { msg_send_usize_0(results, sel(b"count\0")) };
                let obj_at = sel(b"objectAtIndex:\0");
                let top_cand = sel(b"topCandidates:\0");
                let str_sel = sel(b"string\0");
                let utf8_sel = sel(b"UTF8String\0");
                let count_sel = sel(b"count\0");
                for i in 0..count {
                    let obs = unsafe { msg_send_1_usize(results, obj_at, i) };
                    if obs.is_null() {
                        continue;
                    }
                    let cands = unsafe { msg_send_1_usize(obs, top_cand, 1) };
                    if cands.is_null() || unsafe { msg_send_usize_0(cands, count_sel) } == 0 {
                        continue;
                    }
                    let best = unsafe { msg_send_1_usize(cands, obj_at, 0) };
                    if best.is_null() {
                        continue;
                    }
                    let ns_str = unsafe { msg_send_0(best, str_sel) };
                    if ns_str.is_null() {
                        continue;
                    }
                    let utf8 = unsafe { msg_send_cstr_0(ns_str, utf8_sel) };
                    if !utf8.is_null() {
                        let s = unsafe { CStr::from_ptr(utf8).to_string_lossy() };
                        if !s.trim().is_empty() {
                            lines.push(s.trim().to_string());
                        }
                    }
                }
            }
            Ok(normalize_ocr_text(&lines.join("\n")))
        };

        unsafe {
            msg_send_void_0(request, sel(b"release\0"));
            msg_send_void_0(handler, sel(b"release\0"));
        }
        out
    }
}

// ── Windows: `Windows.Media.Ocr` ────────────────────────────────────────────────────────────

/// Normalizes a canonicalized Windows path for `StorageFile::GetFileFromPathAsync`, which
/// rejects extended-length `\\?\` prefixes. Converts verbatim UNC prefixes (`\\?\UNC\server\share`)
/// case-insensitively to standard UNC paths (`\\server\share`) before stripping `\\?\`, preserving
/// exact case and Unicode characters in server, share, and file segments.
#[cfg(any(windows, test))]
fn normalize_windows_ocr_path(raw: &str) -> Cow<'_, str> {
    if raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\?\UNC\"))
    {
        return Cow::Owned(format!(r"\\{}", &raw[8..]));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return Cow::Borrowed(rest);
    }
    Cow::Borrowed(raw)
}

#[cfg(windows)]
mod windows_ocr {
    use std::path::Path;
    use std::sync::LazyLock;

    use windows::Graphics::Imaging::BitmapDecoder;
    use windows::Media::Ocr::OcrEngine as WinOcrEngine;
    use windows::Storage::{FileAccessMode, StorageFile};
    use windows::Win32::System::Com::CoIncrementMTAUsage;
    use windows::core::HSTRING;

    use super::{OcrAvailability, OcrError, normalize_ocr_text};

    fn create_engine() -> windows::core::Result<WinOcrEngine> {
        // windows-rs caches agile WinRT factories for the process lifetime. Tearing down
        // the last COM apartment between calls can leave those factories dangling.
        static MTA: LazyLock<windows::core::Result<()>> = LazyLock::new(|| {
            // SAFETY: Acquire one process-wide MTA reference for the lifetime of the
            // cached factories. This leaves any existing UI thread apartment unchanged.
            unsafe { CoIncrementMTAUsage() }.map(|_| ())
        });
        MTA.clone()?;
        WinOcrEngine::TryCreateFromUserProfileLanguages()
    }

    pub fn check_availability() -> OcrAvailability {
        // Settings and the inspector can request this on every frame.
        static STATUS: LazyLock<OcrAvailability> = LazyLock::new(probe_availability);
        STATUS.clone()
    }

    fn probe_availability() -> OcrAvailability {
        match create_engine() {
            Ok(_) => OcrAvailability::Available {
                engine_id: "windows-ocr".to_string(),
                label: "Windows OCR (on-device)".to_string(),
            },
            Err(e) => OcrAvailability::Unavailable {
                reason: format!("Windows OCR language pack unavailable ({e})"),
                setup_hint: "Install a Windows language pack with Optical Character Recognition in Windows Settings → Time & Language → Language & Region, then restart Suzaku.".to_string(),
            },
        }
    }

    pub fn recognize_text(path: &Path) -> std::result::Result<String, OcrError> {
        let engine = create_engine()
            .map_err(|e| OcrError::Unavailable(format!("Windows.Media.Ocr init failed: {e}")))?;

        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let raw_path = abs.to_string_lossy();
        // StorageFile::GetFileFromPathAsync rejects extended-length `\\?\` prefixes and needs
        // verbatim UNC prefixes (`\\?\UNC\server\share`) normalized back to `\\server\share`.
        let win_path = super::normalize_windows_ocr_path(&raw_path);
        let hpath = HSTRING::from(win_path.as_ref());

        let file = StorageFile::GetFileFromPathAsync(&hpath)
            .and_then(|op| op.join())
            .map_err(|e| OcrError::Transient(format!("open StorageFile: {e}")))?;
        let stream = file
            .OpenAsync(FileAccessMode::Read)
            .and_then(|op| op.join())
            .map_err(|e| OcrError::Transient(format!("open image stream: {e}")))?;
        let decoder = BitmapDecoder::CreateAsync(&stream)
            .and_then(|op| op.join())
            .map_err(|e| OcrError::Unsupported(format!("decode image bitmap: {e}")))?;
        let bitmap = decoder
            .GetSoftwareBitmapAsync()
            .and_then(|op| op.join())
            .map_err(|e| OcrError::Unsupported(format!("extract SoftwareBitmap: {e}")))?;
        let result = engine
            .RecognizeAsync(&bitmap)
            .and_then(|op| op.join())
            .map_err(|e| OcrError::Transient(format!("Windows.Media.Ocr recognize: {e}")))?;

        let mut lines = Vec::new();
        if let Ok(win_lines) = result.Lines() {
            for line in win_lines {
                if let Ok(t) = line.Text() {
                    let s = t.to_string_lossy();
                    if !s.trim().is_empty() {
                        lines.push(s.trim().to_string());
                    }
                }
            }
        }
        if !lines.is_empty() {
            return Ok(normalize_ocr_text(&lines.join("\n")));
        }
        let text = result
            .Text()
            .map_err(|e| OcrError::Transient(format!("read OCR text: {e}")))?
            .to_string_lossy();
        Ok(normalize_ocr_text(&text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::SchedulerConfig;

    #[cfg(windows)]
    #[test]
    fn windows_ocr_survives_repeated_probes_and_worker_exits() {
        let status = windows_ocr::check_availability();
        assert_eq!(windows_ocr::check_availability(), status);
        for _ in 0..2 {
            let result = std::thread::spawn(|| {
                let image = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../phoenix-desktop/assets/suzaku-icon-64.png");
                windows_ocr::recognize_text(&image)
            })
            .join()
            .expect("OCR worker");
            if status.is_available() {
                result.expect("recognize a valid PNG");
            } else {
                assert!(matches!(result, Err(OcrError::Unavailable(_))));
            }
        }
    }

    #[test]
    fn normalize_ocr_text_strips_blank_lines_and_outer_whitespace() {
        assert_eq!(
            normalize_ocr_text("  Hello World  \n\n  Line 2\t\n   \n東京  "),
            "Hello World\nLine 2\n東京"
        );
        assert_eq!(normalize_ocr_text("   \n\t  "), "");
    }

    #[test]
    fn tesseract_engine_degrades_cleanly_when_binary_absent() {
        let engine = TesseractCliEngine::with_binary(None);
        let avail = engine.availability();
        assert!(!avail.is_available());
        assert!(avail.setup_hint().is_some());

        let tmp = tempfile::NamedTempFile::new().expect("temp file");
        let err = engine.extract_text(tmp.path()).unwrap_err();
        assert!(matches!(err, OcrError::Unavailable(_)));
    }

    #[cfg(unix)]
    #[test]
    fn tesseract_has_time_and_output_limits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for (idx, (script, timeout, message)) in [
            ("exec sleep 30", Duration::from_millis(100), "timed out"),
            ("exec yes", Duration::from_secs(5), "exceeded"),
        ]
        .into_iter()
        .enumerate()
        {
            let exe = dir.path().join(format!("ocr-{idx}"));
            std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            let error = run_tesseract(&exe, &exe, Some("eng"), timeout).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn tesseract_cli_adapter_extracts_stdout_passes_langs_and_maps_errors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let fake_img = dir.path().join("shot.png");
        std::fs::write(&fake_img, b"fake png bytes").expect("write img");

        let args_log = dir.path().join("args.txt");
        let script = dir.path().join("fake-tesseract");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"--list-langs\" ]; then\n\
                   echo 'List of available languages in \"/usr/share/tessdata/\" (4):'\n\
                   echo 'eng'\n\
                   echo 'jpn'\n\
                   echo 'osd'\n\
                   echo 'equ'\n\
                   exit 0\n\
                 fi\n\
                 printf '%s\\n' \"$@\" > '{}'\n\
                 echo '  Error: ECONNREFUSED  '\n\
                 echo ''\n\
                 echo '  Retry now  '\n",
                args_log.display()
            ),
        )
        .expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");

        let engine = TesseractCliEngine::with_binary(Some(script));
        engine.set_language_preferences(&[], Locale::Ja);
        let avail = engine.availability();
        assert!(avail.is_available());
        assert!(avail.label().contains("jpn+eng"), "got {}", avail.label());

        let extracted = engine.extract_text(&fake_img).expect("extract");
        assert_eq!(extracted, "Error: ECONNREFUSED\nRetry now");

        let logged = std::fs::read_to_string(&args_log).expect("read args");
        let args: Vec<&str> = logged.lines().collect();
        let l_idx = args.iter().position(|a| *a == "-l").expect("-l flag");
        assert_eq!(args.get(l_idx + 1).copied(), Some("jpn+eng"));
    }

    #[cfg(unix)]
    #[test]
    fn tesseract_non_english_only_and_zero_usable_packs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let fake_img = dir.path().join("shot.png");
        std::fs::write(&fake_img, b"fake png bytes").expect("write img");

        // Only `jpn` installed (no `eng`).
        let jpn_only = dir.path().join("tesseract-jpn");
        std::fs::write(
            &jpn_only,
            "#!/bin/sh\n\
             if [ \"$1\" = \"--list-langs\" ]; then\n\
               echo 'List of available languages (2):'\n\
               echo 'jpn'\n\
               echo 'osd'\n\
               exit 0\n\
             fi\n\
             echo \"LANGS:$4\"\n",
        )
        .expect("write jpn script");
        std::fs::set_permissions(&jpn_only, std::fs::Permissions::from_mode(0o755)).unwrap();

        let engine = TesseractCliEngine::with_binary(Some(jpn_only));
        assert!(engine.availability().is_available());
        let extracted = engine.extract_text(&fake_img).expect("extract jpn");
        assert_eq!(extracted, "LANGS:jpn");

        // Only utility packs (`osd`, `snum`, `equ`) installed -> Unavailable with setup hint.
        let empty_packs = dir.path().join("tesseract-empty");
        std::fs::write(
            &empty_packs,
            "#!/bin/sh\n\
             if [ \"$1\" = \"--list-langs\" ]; then\n\
               echo 'List of available languages (3):'\n\
               echo 'osd'\n\
               echo 'equ'\n\
               echo 'snum'\n\
               exit 0\n\
             fi\n\
             exit 1\n",
        )
        .expect("write empty script");
        std::fs::set_permissions(&empty_packs, std::fs::Permissions::from_mode(0o755)).unwrap();

        let engine = TesseractCliEngine::with_binary(Some(empty_packs));
        let avail = engine.availability();
        assert!(!avail.is_available());
        assert!(
            avail
                .setup_hint()
                .is_some_and(|h| h.contains("tesseract-ocr-eng")),
            "expected language-pack hint, got {avail:?}"
        );
        assert!(matches!(
            engine.extract_text(&fake_img),
            Err(OcrError::Unavailable(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn detect_tesseract_ignores_non_executable_and_reprobes_until_found() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir1 = tempfile::tempdir().expect("dir1");
        let dir2 = tempfile::tempdir().expect("dir2");

        // Non-executable file named `tesseract` in dir1 must be ignored.
        let non_exec = dir1.path().join("tesseract");
        std::fs::write(&non_exec, "#!/bin/sh\necho nope\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

        let path_only_non_exec = std::env::join_paths([dir1.path()]).unwrap();
        assert_eq!(
            detect_tesseract_binary_in_paths(Some(&path_only_non_exec)),
            None
        );

        // Executable file in dir2 is found after skipping non-executable in dir1.
        let exec = dir2.path().join("tesseract");
        std::fs::write(
            &exec,
            "#!/bin/sh\n\
             if [ \"$1\" = \"--list-langs\" ]; then\n\
               echo 'List of available languages (1):'\n\
               echo 'eng'\n\
               exit 0\n\
             fi\n\
             echo ok\n",
        )
        .unwrap();
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();

        let joined = std::env::join_paths([dir1.path(), dir2.path()]).unwrap();
        assert_eq!(
            detect_tesseract_binary_in_paths(Some(&joined)),
            Some(exec.clone())
        );

        // Positive-only caching: misses re-probe, positive result is cached.
        let installed = Arc::new(AtomicBool::new(false));
        let probes = Arc::new(AtomicUsize::new(0));
        let installed_c = Arc::clone(&installed);
        let probes_c = Arc::clone(&probes);
        let exec_c = exec.clone();
        let engine = TesseractCliEngine::with_probe(move || {
            probes_c.fetch_add(1, Ordering::SeqCst);
            installed_c.load(Ordering::SeqCst).then(|| exec_c.clone())
        });

        assert!(!engine.availability().is_available());
        assert!(!engine.availability().is_available());
        assert_eq!(probes.load(Ordering::SeqCst), 2, "must re-probe after miss");

        // Now user installs tesseract without restarting Suzaku.
        installed.store(true, Ordering::SeqCst);
        assert!(engine.availability().is_available());
        assert_eq!(probes.load(Ordering::SeqCst), 3);

        // Subsequent availability check reuses cached binary without re-probing PATH.
        assert!(engine.availability().is_available());
        assert_eq!(probes.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn parse_and_select_tesseract_languages_filters_caps_and_falls_back() {
        let raw = "\
List of available languages in \"/usr/share/tesseract-ocr/5/tessdata/\" (9):
chi_sim
deu
eng
equ
fra
jpn
jpn_vert
kor
osd
rus
snum
";
        let installed = parse_tesseract_list_langs(raw);
        assert_eq!(
            installed,
            vec![
                "chi_sim", "deu", "eng", "fra", "jpn", "jpn_vert", "kor", "rus"
            ]
        );

        // Auto mode prioritizes UI locale + eng, excludes _vert until horizontal slots are filled,
        // and caps at MAX_AUTO_TESSERACT_LANGS (4).
        let auto_ja = select_tesseract_languages(&installed, &[], Locale::Ja, 4);
        assert!(auto_ja.auto_mode);
        assert!(auto_ja.missing.is_empty());
        assert_eq!(auto_ja.active, vec!["jpn", "eng", "chi_sim", "deu"]);

        // Custom mode uses user selection and reports uninstalled packs.
        let custom = select_tesseract_languages(
            &installed,
            &["eng".into(), "spa".into(), "kor".into()],
            Locale::En,
            4,
        );
        assert!(!custom.auto_mode);
        assert_eq!(custom.active, vec!["eng", "kor"]);
        assert_eq!(custom.missing, vec!["spa"]);

        // If every selected pack was uninstalled, fall back safely to auto mode while reporting missing.
        let fallback =
            select_tesseract_languages(&installed, &["spa".into(), "ita".into()], Locale::Ru, 4);
        assert!(fallback.auto_mode);
        assert_eq!(fallback.missing, vec!["spa", "ita"]);
        assert_eq!(fallback.active, vec!["rus", "eng", "chi_sim", "deu"]);
    }

    #[test]
    fn normalize_windows_ocr_path_handles_unc_verbatim_local_and_unicode() {
        assert_eq!(
            normalize_windows_ocr_path(r"\\?\UNC\server\share\img.png"),
            r"\\server\share\img.png"
        );
        assert_eq!(
            normalize_windows_ocr_path(r"\\?\unc\NAS01\PhotoShare\Sub\IMG_001.PNG"),
            r"\\NAS01\PhotoShare\Sub\IMG_001.PNG"
        );
        assert_eq!(
            normalize_windows_ocr_path(r"\\?\Unc\nas\share\東京\写真.png"),
            r"\\nas\share\東京\写真.png"
        );
        assert_eq!(
            normalize_windows_ocr_path(r"\\?\C:\dir\img.png"),
            r"C:\dir\img.png"
        );
        assert_eq!(
            normalize_windows_ocr_path(r"\\server\share\img.png"),
            r"\\server\share\img.png"
        );
        assert_eq!(
            normalize_windows_ocr_path(r"C:\dir\img.png"),
            r"C:\dir\img.png"
        );
        assert_eq!(normalize_windows_ocr_path("日本語.png"), "日本語.png");
    }

    #[test]
    fn enqueue_ocr_job_uses_priority_tiers_and_retries_transient_errors() {
        let mut queue = BackfillQueue::new(SchedulerConfig {
            max_concurrency: 2,
            max_retries: 2,
            idle_only: false,
            paused: false,
        });
        enqueue_ocr_job(&mut queue, ItemId(1), BackfillPriority::BackgroundIdle);
        enqueue_ocr_job(&mut queue, ItemId(2), BackfillPriority::CurrentFolder);
        enqueue_ocr_job(&mut queue, ItemId(3), BackfillPriority::ViewportNow);

        let first = queue.claim_batch(2, true);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].item_id, ItemId(3));
        assert_eq!(first[0].model_id, OCR_MODEL_ID);
        assert_eq!(first[1].item_id, ItemId(2));

        // Simulate transient error on item 3: re-queued until max_retries (2) is exceeded.
        queue.mark_failed(&first[0]);
        queue.mark_succeeded(&first[1]);
        assert_eq!(queue.progress_snapshot().completed, 1);
        assert_eq!(queue.dead_letter().len(), 0);

        for _ in 0..2 {
            let retry = queue.claim_batch(1, true);
            assert_eq!(retry[0].item_id, ItemId(3));
            queue.mark_failed(&retry[0]);
        }
        assert_eq!(queue.dead_letter().len(), 1);
        assert_eq!(queue.dead_letter()[0].item_id, ItemId(3));
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_command_works_inside_current_thread_tokio_runtime() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current-thread runtime");
        rt.block_on(async {
            let out = run_bounded_command(
                Path::new("/bin/sh"),
                &[OsStr::new("-c"), OsStr::new("printf hello")],
                Duration::from_secs(5),
                1024,
                "timeout",
            )
            .expect("must not panic or fail inside Tokio runtime");
            assert!(out.status.success());
            assert_eq!(out.stdout, b"hello");

            let err = run_bounded_command(
                Path::new("/bin/sh"),
                &[OsStr::new("-c"), OsStr::new("printf 1234567890")],
                Duration::from_secs(5),
                4,
                "timeout",
            )
            .expect_err("must reject output exceeding limit");
            assert!(matches!(err, OcrError::Transient(msg) if msg.contains("limit")));
        });
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_command_timeout_kills_grandchild_without_hanging() {
        let started = std::time::Instant::now();
        let err = run_bounded_command(
            Path::new("/bin/sh"),
            &[OsStr::new("-c"), OsStr::new("sleep 6 & wait")],
            Duration::from_millis(500),
            4096,
            "ocr timed out",
        )
        .expect_err("must time out");
        assert!(matches!(err, OcrError::Transient(msg) if msg == "ocr timed out"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must not block waiting on grandchild: {:?}",
            started.elapsed()
        );
    }
}
