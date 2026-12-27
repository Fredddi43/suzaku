//! On-device native OS OCR engines for extracting visible text from still images.
//!
//! All recognition runs 100% locally on the host device without sending image data to any
//! external service:
//! - **macOS**: Apple Vision (`VNRecognizeTextRequest` + `VNImageRequestHandler`), supporting
//!   Latin and CJK scripts with language correction and automatic language detection.
//! - **Windows**: `Windows.Media.Ocr` (`OcrEngine::TryCreateFromUserProfileLanguages`).
//! - **Linux / other Unix**: optional local `tesseract` CLI adapter; degrades cleanly when
//!   `tesseract` is not installed.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use phoenix_core::ItemId;
use serde::{Deserialize, Serialize};

use crate::scheduler::{BackfillJob, BackfillPriority, BackfillQueue};

/// Canonical model identifier used for OCR jobs in [`BackfillQueue`].
pub const OCR_MODEL_ID: &str = "native-ocr";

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
}

/// Optional local `tesseract` CLI adapter (used on Linux and also testable on any Unix host).
#[derive(Debug, Clone)]
pub struct TesseractCliEngine {
    binary: Option<PathBuf>,
}

impl Default for TesseractCliEngine {
    fn default() -> Self {
        static DETECTED: OnceLock<Option<PathBuf>> = OnceLock::new();
        let binary = DETECTED.get_or_init(detect_tesseract_binary).clone();
        Self { binary }
    }
}

impl TesseractCliEngine {
    /// Creates an adapter targeting a specific executable path (useful for tests or custom installs).
    pub fn with_binary(path: Option<PathBuf>) -> Self {
        Self { binary: path }
    }
}

impl OcrEngine for TesseractCliEngine {
    fn engine_id(&self) -> &str {
        "tesseract"
    }

    fn availability(&self) -> OcrAvailability {
        if self.binary.is_some() {
            OcrAvailability::Available {
                engine_id: "tesseract".to_string(),
                label: "Tesseract OCR (local CLI)".to_string(),
            }
        } else {
            OcrAvailability::Unavailable {
                reason: "No local OCR engine detected".to_string(),
                setup_hint: "Install Tesseract OCR (for example: sudo apt install tesseract-ocr) and restart Suzaku to enable automatic local image text search on Linux.".to_string(),
            }
        }
    }

    fn extract_text(&self, image_path: &Path) -> std::result::Result<String, OcrError> {
        let Some(binary) = &self.binary else {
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
        let output = run_tesseract(binary, image_path, Duration::from_secs(60))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let lower = stderr.to_ascii_lowercase();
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
}

// A corrupt image must not stall the library's only recognition worker or
// exhaust its memory. Drain both pipes concurrently and reap the child on error.
fn run_tesseract(binary: &Path, path: &Path, timeout: Duration) -> Result<Output, OcrError> {
    use tokio::io::{AsyncRead, AsyncReadExt};
    async fn read_output(pipe: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
        const LIMIT: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        pipe.take(LIMIT + 1).read_to_end(&mut bytes).await?;
        if bytes.len() as u64 > LIMIT {
            return Err(std::io::Error::other("OCR output exceeded 1 MiB"));
        }
        Ok(bytes)
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| OcrError::Transient(e.to_string()))?;
    runtime.block_on(async {
        let mut child = tokio::process::Command::new(binary)
            .arg(path)
            .args(["stdout", "--psm", "3"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    OcrError::Unavailable(format!("tesseract executable not found: {e}"))
                } else {
                    OcrError::Transient(format!("failed to spawn tesseract: {e}"))
                }
            })?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let result = tokio::time::timeout(timeout, async {
            tokio::try_join!(child.wait(), read_output(stdout), read_output(stderr))
        })
        .await;
        match result {
            Ok(Ok((status, stdout, stderr))) => Ok(Output {
                status,
                stdout,
                stderr,
            }),
            failure => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                match failure {
                    Ok(Err(e)) => Err(OcrError::Transient(e.to_string())),
                    _ => Err(OcrError::Transient("Tesseract timed out".into())),
                }
            }
        }
    })
}

fn detect_tesseract_binary() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("tesseract");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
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
        // StorageFile::GetFileFromPathAsync rejects extended-length `\\?\` prefixes.
        let win_path = raw_path.strip_prefix(r"\\?\").unwrap_or(&raw_path);
        let hpath = HSTRING::from(win_path);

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
        let exe = dir.path().join("ocr");
        for (script, timeout, message) in [
            ("exec sleep 30", Duration::from_millis(100), "timed out"),
            ("exec yes", Duration::from_secs(5), "exceeded"),
        ] {
            std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            let error = run_tesseract(&exe, &exe, timeout).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn tesseract_cli_adapter_extracts_stdout_and_maps_errors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let fake_img = dir.path().join("shot.png");
        std::fs::write(&fake_img, b"fake png bytes").expect("write img");

        let script = dir.path().join("fake-tesseract");
        std::fs::write(
            &script,
            "#!/bin/sh\necho '  Error: ECONNREFUSED  '\necho ''\necho '  Retry now  '\n",
        )
        .expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");

        let engine = TesseractCliEngine::with_binary(Some(script));
        assert!(engine.availability().is_available());
        let extracted = engine.extract_text(&fake_img).expect("extract");
        assert_eq!(extracted, "Error: ECONNREFUSED\nRetry now");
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
}
