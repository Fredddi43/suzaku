//! Video metadata probing, poster extraction, faststart remuxing, and on-the-fly HLS
//! transcoding interface (D22).
//!
//! External tools are always invoked through [`std::process::Command`] with explicit argument
//! vectors, so user-supplied paths never pass through a shell. When `ffmpeg`/`ffprobe` are not
//! available the pipeline returns [`PhoenixError::Unsupported`] instead of panicking.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use phoenix_core::{PhoenixError, Result};
use serde_json::Value;

/// Error text shared by every missing-binary path so callers can recognise it reliably.
const MISSING_FFMPEG: &str = "ffmpeg/ffprobe not found on PATH";

/// Playlist written by the HLS segmenter inside the requested output directory.
const HLS_PLAYLIST_FILE: &str = "index.m3u8";

/// How long [`FfmpegVideoPipeline::start_hls_stream`] waits for ffmpeg to publish the playlist.
const HLS_PLAYLIST_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum wall-clock duration for `ffprobe` metadata inspection.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum stdout bytes accepted from `ffprobe` JSON output (4 MiB).
const MAX_PROBE_JSON_BYTES: usize = 4 * 1024 * 1024;

/// Maximum wall-clock duration for single-frame WebP poster extraction.
const POSTER_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum stdout bytes accepted for an extracted WebP poster (16 MiB).
const MAX_POSTER_WEBP_BYTES: usize = 16 * 1024 * 1024;

/// Minimum wall-clock duration for lossless `+faststart` remuxing.
const REMUX_BASE_TIMEOUT: Duration = Duration::from_secs(120);

/// Additional remux timeout budget granted per GiB of input file size.
const REMUX_SECS_PER_GIB: u64 = 30;

/// Maximum wall-clock duration for lossless `+faststart` remuxing (30 minutes).
const REMUX_MAX_TIMEOUT: Duration = Duration::from_secs(1800);

/// Maximum stdout bytes retained from `ffmpeg` during faststart remuxing (64 KiB).
const MAX_REMUX_STDOUT_BYTES: usize = 64 * 1024;

fn remux_timeout_for_bytes(size_bytes: u64) -> Duration {
    const GIB: u64 = 1024 * 1024 * 1024;
    let extra_gibs = size_bytes / GIB;
    let extra_secs = extra_gibs.saturating_mul(REMUX_SECS_PER_GIB);
    REMUX_BASE_TIMEOUT
        .saturating_add(Duration::from_secs(extra_secs))
        .min(REMUX_MAX_TIMEOUT)
}

fn remux_timeout_for_file(input: &Path) -> Duration {
    let size_bytes = std::fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    remux_timeout_for_bytes(size_bytes)
}

/// Maximum byte size accepted for a compact scrub-preview JPEG frame (4 MiB).
pub const MAX_SCRUB_JPEG_BYTES: usize = 4 * 1024 * 1024;

/// Maximum byte size accepted for a full-resolution captured PNG frame (32 MiB).
pub const MAX_CAPTURE_PNG_BYTES: usize = 32 * 1024 * 1024;

/// Maximum stderr bytes retained for single-frame `ffmpeg` invocations (64 KiB).
const FRAME_STDERR_CAP_BYTES: usize = 64 * 1024;

/// Default stdout cap for general `run_cancellable` callers (32 MiB).
const DEFAULT_MAX_STDOUT_BYTES: usize = 32 * 1024 * 1024;

/// Default stderr cap for general `run_cancellable` callers (4 MiB).
const DEFAULT_MAX_STDERR_BYTES: usize = 4 * 1024 * 1024;

/// Upper bound on the amount of stderr embedded in error messages.
const STDERR_CHARS: usize = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoProbe {
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub codec: String,
    pub has_audio: bool,
    pub faststart_ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsSessionSpec {
    pub playlist_path: PathBuf,
    pub max_height: u32,
    pub hw_accel: Option<String>,
}

/// Droppable handle owning a running HLS `ffmpeg` transcode process started by
/// [`FfmpegVideoPipeline::start_hls_stream_guarded`].
///
/// Calling [`Self::stop`] or dropping the handle kills and reaps the child process so
/// switching videos or shutting down never leaves orphaned `ffmpeg` encoders running.
#[derive(Debug)]
pub struct HlsSessionHandle {
    spec: HlsSessionSpec,
    child: Option<std::process::Child>,
}

impl HlsSessionHandle {
    /// Metadata for the HLS session.
    pub fn spec(&self) -> &HlsSessionSpec {
        &self.spec
    }

    /// Returns `true` if the underlying `ffmpeg` segmenter is still running.
    pub fn is_running(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(_)) => {
                self.child = None;
                false
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Kills and reaps the underlying `ffmpeg` process immediately (idempotent).
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for HlsSessionHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub trait VideoPipeline: Send + Sync {
    fn probe(&self, path: &Path) -> Result<VideoProbe>;
    fn extract_poster_webp(&self, path: &Path, max_edge: u32) -> Result<Vec<u8>>;
    fn remux_faststart(&self, input: &Path, output: &Path) -> Result<()>;
    fn start_hls_stream(
        &self,
        input: &Path,
        output_dir: &Path,
        max_height: u32,
    ) -> Result<HlsSessionSpec>;
}

/// [`VideoPipeline`] backed by the `ffprobe` and `ffmpeg` binaries.
#[derive(Debug, Clone)]
pub struct FfmpegVideoPipeline {
    ffprobe_program: OsString,
    ffmpeg_program: OsString,
}

impl Default for FfmpegVideoPipeline {
    fn default() -> Self {
        Self {
            ffprobe_program: resolve_ffprobe_program(),
            ffmpeg_program: resolve_ffmpeg_program(),
        }
    }
}

impl FfmpegVideoPipeline {
    pub fn new() -> Self {
        Self::default()
    }

    /// Use alternative binaries instead of resolving `ffprobe`/`ffmpeg` from `PATH`.
    #[cfg(test)]
    pub(crate) fn with_programs(ffprobe: impl Into<OsString>, ffmpeg: impl Into<OsString>) -> Self {
        Self {
            ffprobe_program: ffprobe.into(),
            ffmpeg_program: ffmpeg.into(),
        }
    }

    fn spawn_error(program: &OsStr, error: std::io::Error) -> PhoenixError {
        if error.kind() == std::io::ErrorKind::NotFound {
            tracing::warn!(program = %program.to_string_lossy(), "media tool not found");
            PhoenixError::Unsupported(MISSING_FFMPEG.into())
        } else {
            PhoenixError::Io(error)
        }
    }

    pub(crate) fn ffmpeg_command(&self) -> Command {
        let mut command = Command::new(&self.ffmpeg_program);
        command.stdin(Stdio::null());
        hide_console_window(&mut command);
        command
    }

    pub(crate) fn ffmpeg_program(&self) -> &OsStr {
        &self.ffmpeg_program
    }

    pub(crate) fn spawn_error_pub(program: &OsStr, error: std::io::Error) -> PhoenixError {
        Self::spawn_error(program, error)
    }

    /// Validates a caller-supplied seek timestamp in seconds (must be finite and non-negative).
    fn validate_seek_secs(time_secs: f64) -> Result<f64> {
        if !time_secs.is_finite() || time_secs < 0.0 {
            return Err(PhoenixError::InvalidInput(format!(
                "invalid frame seek timestamp: {time_secs}"
            )));
        }
        Ok(time_secs)
    }

    /// Decodes one still frame of `path` at `time_secs` as a compact JPEG scaled so neither side
    /// exceeds `max_edge`, killing and reaping `ffmpeg` if it exceeds `timeout`.
    ///
    /// Rejects negative or non-finite timestamps with [`PhoenixError::InvalidInput`]. When
    /// `time_secs` lands right at or past the last video frame and `ffmpeg` yields no bytes,
    /// retries once near the tail (`-sseof -0.1`) so end-of-clip scrubbing still yields the final
    /// frame.
    pub fn extract_frame_jpeg(
        &self,
        path: &Path,
        time_secs: f64,
        max_edge: u32,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        self.extract_frame_jpeg_cancellable(path, time_secs, max_edge, timeout, &|| false)
    }

    /// Cancellable variant of [`Self::extract_frame_jpeg`]. Polls `cancelled` while `ffmpeg` runs
    /// and kills & reaps the subprocess promptly when it becomes `true`. Output is capped at
    /// [`MAX_SCRUB_JPEG_BYTES`].
    pub fn extract_frame_jpeg_cancellable(
        &self,
        path: &Path,
        time_secs: f64,
        max_edge: u32,
        timeout: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>> {
        let seek_secs = Self::validate_seek_secs(time_secs)?;
        let max_edge = max_edge.max(1);
        let scale = format!(
            "scale='min(iw,{max_edge})':'min(ih,{max_edge})':force_original_aspect_ratio=decrease"
        );
        let build = |use_eof_fallback: bool| {
            let mut command = self.ffmpeg_command();
            command.arg("-hide_banner").arg("-loglevel").arg("error");
            if use_eof_fallback {
                command.arg("-sseof").arg("-0.1");
            } else {
                command.arg("-ss").arg(format!("{seek_secs:.3}"));
            }
            command
                .arg("-i")
                .arg(path)
                .arg("-frames:v")
                .arg("1")
                .arg("-vf")
                .arg(&scale)
                .arg("-strict")
                .arg("unofficial")
                .arg("-q:v")
                .arg("6")
                .arg("-f")
                .arg("image2pipe")
                .arg("-c:v")
                .arg("mjpeg")
                .arg("pipe:1");
            command
        };
        let bytes = self.run_frame_extract(
            path,
            seek_secs,
            timeout,
            MAX_SCRUB_JPEG_BYTES,
            cancelled,
            build,
        )?;
        if !bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            return Err(PhoenixError::Protocol(format!(
                "ffmpeg scrub preview for {} is not a valid JPEG",
                path.display()
            )));
        }
        Ok(bytes)
    }

    /// Decodes one full-resolution still frame of `path` at `time_secs` as a lossless PNG,
    /// killing and reaping `ffmpeg` if it exceeds `timeout`. Rejects negative or non-finite
    /// timestamps with [`PhoenixError::InvalidInput`].
    pub fn extract_frame_png(
        &self,
        path: &Path,
        time_secs: f64,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        self.extract_frame_png_cancellable(path, time_secs, timeout, &|| false)
    }

    /// Cancellable variant of [`Self::extract_frame_png`]. Output is capped at
    /// [`MAX_CAPTURE_PNG_BYTES`].
    pub fn extract_frame_png_cancellable(
        &self,
        path: &Path,
        time_secs: f64,
        timeout: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>> {
        let seek_secs = Self::validate_seek_secs(time_secs)?;
        let build = |use_eof_fallback: bool| {
            let mut command = self.ffmpeg_command();
            command.arg("-hide_banner").arg("-loglevel").arg("error");
            if use_eof_fallback {
                command.arg("-sseof").arg("-0.1");
            } else {
                command.arg("-ss").arg(format!("{seek_secs:.3}"));
            }
            command
                .arg("-i")
                .arg(path)
                .arg("-frames:v")
                .arg("1")
                .arg("-f")
                .arg("image2pipe")
                .arg("-c:v")
                .arg("png")
                .arg("pipe:1");
            command
        };
        let bytes = self.run_frame_extract(
            path,
            seek_secs,
            timeout,
            MAX_CAPTURE_PNG_BYTES,
            cancelled,
            build,
        )?;
        if !bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
            return Err(PhoenixError::Protocol(format!(
                "ffmpeg captured frame for {} is not a valid PNG",
                path.display()
            )));
        }
        Ok(bytes)
    }

    fn run_frame_extract(
        &self,
        path: &Path,
        seek_secs: f64,
        timeout: Duration,
        max_stdout_bytes: usize,
        cancelled: &dyn Fn() -> bool,
        build: impl Fn(bool) -> Command,
    ) -> Result<Vec<u8>> {
        if cancelled() {
            return Err(cancelled_error());
        }
        let started = Instant::now();
        let output = match run_cancellable_bounded(
            build(false),
            cancelled,
            timeout,
            max_stdout_bytes,
            FRAME_STDERR_CAP_BYTES,
        ) {
            Ok(RunOutcome::Done(output)) => output,
            Ok(RunOutcome::Cancelled) => return Err(cancelled_error()),
            Ok(RunOutcome::OutputTooLarge) => {
                return Err(PhoenixError::InvalidInput(format!(
                    "ffmpeg frame for {} exceeded the {max_stdout_bytes} byte limit",
                    path.display()
                )));
            }
            Ok(RunOutcome::TimedOut) => {
                return Err(PhoenixError::InvalidInput(format!(
                    "ffmpeg took longer than {:.1}s to extract a frame of {} at {seek_secs:.2}s",
                    timeout.as_secs_f32(),
                    path.display()
                )));
            }
            Err(error) => return Err(Self::spawn_error(&self.ffmpeg_program, error)),
        };
        if output.status.success() && !output.stdout.is_empty() {
            return Ok(output.stdout);
        }
        if output.stdout.is_empty() && seek_secs > 0.0 && !cancelled() {
            let remaining = timeout.saturating_sub(started.elapsed());
            if !remaining.is_zero() {
                let fallback = match run_cancellable_bounded(
                    build(true),
                    cancelled,
                    remaining,
                    max_stdout_bytes,
                    FRAME_STDERR_CAP_BYTES,
                ) {
                    Ok(RunOutcome::Done(out)) => out,
                    Ok(RunOutcome::Cancelled) => return Err(cancelled_error()),
                    Ok(RunOutcome::OutputTooLarge) => {
                        return Err(PhoenixError::InvalidInput(format!(
                            "ffmpeg tail frame for {} exceeded the {max_stdout_bytes} byte limit",
                            path.display()
                        )));
                    }
                    Ok(RunOutcome::TimedOut) => {
                        return Err(PhoenixError::InvalidInput(format!(
                            "ffmpeg timed out extracting tail frame of {}",
                            path.display()
                        )));
                    }
                    Err(error) => return Err(Self::spawn_error(&self.ffmpeg_program, error)),
                };
                if fallback.status.success() && !fallback.stdout.is_empty() {
                    return Ok(fallback.stdout);
                }
            }
        }
        Err(PhoenixError::InvalidInput(format!(
            "ffmpeg could not extract a frame of {} at {seek_secs:.2}s ({}): {}",
            path.display(),
            output.status,
            stderr_snippet(&output.stderr)
        )))
    }

    /// Decodes one still frame of `path` at `time_secs` (the nearest earlier keyframe is
    /// seeked to first: `-ss` goes before `-i`), scaled so neither side exceeds `max_edge`.
    /// Gives up after [`SCRUB_FRAME_TIMEOUT`].
    pub fn extract_scrub_frame(
        &self,
        path: &Path,
        time_secs: f64,
        max_edge: u32,
    ) -> Result<ScrubFrame> {
        self.extract_scrub_frame_with(path, time_secs, max_edge, &|| false, SCRUB_FRAME_TIMEOUT)
            .map_err(FrameError::into_error)
    }

    fn extract_scrub_frame_with(
        &self,
        path: &Path,
        time_secs: f64,
        max_edge: u32,
        cancelled: &dyn Fn() -> bool,
        timeout: Duration,
    ) -> std::result::Result<ScrubFrame, FrameError> {
        let max_edge = max_edge.max(1);
        let scale = format!(
            "scale='min(iw,{max_edge})':'min(ih,{max_edge})':force_original_aspect_ratio=decrease"
        );
        let mut command = self.ffmpeg_command();
        command
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-ss")
            .arg(format!("{:.3}", time_secs.max(0.0)))
            .arg("-i")
            .arg(path)
            .arg("-frames:v")
            .arg("1")
            .arg("-vf")
            .arg(scale)
            .arg("-f")
            .arg("image2pipe")
            .arg("-c:v")
            .arg("png")
            .arg("pipe:1");
        let output = match run_cancellable(command, cancelled, timeout) {
            Ok(RunOutcome::Done(output)) => output,
            Ok(RunOutcome::Cancelled) => return Err(FrameError::Cancelled),
            Ok(RunOutcome::OutputTooLarge) => {
                return Err(FrameError::Failed(PhoenixError::InvalidInput(format!(
                    "ffmpeg scrub frame of {} at {time_secs:.2}s exceeded output size limit",
                    path.display()
                ))));
            }
            Ok(RunOutcome::TimedOut) => {
                return Err(FrameError::Failed(PhoenixError::InvalidInput(format!(
                    "ffmpeg took longer than {}s to decode a frame of {} at {time_secs:.2}s",
                    timeout.as_secs_f32(),
                    path.display()
                ))));
            }
            Err(error) => {
                return Err(FrameError::Spawn(Self::spawn_error(
                    &self.ffmpeg_program,
                    error,
                )));
            }
        };
        if !output.status.success() || output.stdout.is_empty() {
            return Err(FrameError::Failed(PhoenixError::InvalidInput(format!(
                "ffmpeg could not decode a frame of {} at {time_secs:.2}s ({}): {}",
                path.display(),
                output.status,
                stderr_snippet(&output.stderr)
            ))));
        }
        let decoded = image::load_from_memory_with_format(&output.stdout, image::ImageFormat::Png)
            .map_err(|error| {
                FrameError::Failed(PhoenixError::Protocol(format!(
                    "ffmpeg frame is not a valid PNG: {error}"
                )))
            })?
            .to_rgba8();
        Ok(ScrubFrame {
            width: decoded.width(),
            height: decoded.height(),
            rgba: decoded.into_raw(),
        })
    }

    /// Decodes `count` evenly spaced frames of a `duration_ms` clip (see [`scrub_times`]) and
    /// returns one slot per sample time: `None` for a frame that failed or timed out.
    ///
    /// `cancelled` is polled while each `ffmpeg` runs; once it reports `true` the process is
    /// killed and reaped at once and the call fails with [`PhoenixError::InvalidInput`]. A
    /// missing `ffmpeg` is [`PhoenixError::Unsupported`] so the caller can fall back to the
    /// poster. The whole strip gets [`SCRUB_VIDEO_TIMEOUT`]; frames not decoded by then are
    /// `None`. A clip with no decodable frame at all is an error.
    pub fn extract_scrub_slots(
        &self,
        path: &Path,
        duration_ms: u64,
        count: usize,
        max_edge: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<Option<ScrubFrame>>> {
        let times = scrub_times(duration_ms, count);
        if times.is_empty() {
            return Ok(Vec::new());
        }
        let started = Instant::now();
        // Fast path: run up to 4 concurrent `ffmpeg` seeks in parallel (4× faster than 16
        // sequential spawns so all 16 distinct frames finish well before the timeout!).
        let mut slots: Vec<Option<ScrubFrame>> = vec![None; times.len()];
        let mut first_error: Option<PhoenixError> = None;
        let cancelled_flag = std::sync::atomic::AtomicBool::new(false);
        for chunk_start in (0..times.len()).step_by(4) {
            if cancelled() || cancelled_flag.load(std::sync::atomic::Ordering::Acquire) {
                return Err(cancelled_error());
            }
            let remaining = SCRUB_VIDEO_TIMEOUT.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            let chunk_end = (chunk_start + 4).min(times.len());
            let chunk_len = chunk_end - chunk_start;
            let timeout = SCRUB_FRAME_TIMEOUT.min(remaining);
            let done_count = std::sync::atomic::AtomicUsize::new(0);
            let results: Vec<std::result::Result<ScrubFrame, FrameError>> =
                std::thread::scope(|s| {
                    let handles: Vec<_> = times[chunk_start..chunk_end]
                        .iter()
                        .map(|&time| {
                            let cancelled_ref = &cancelled_flag;
                            let done_ref = &done_count;
                            s.spawn(move || {
                                let res = self.extract_scrub_frame_with(
                                    path,
                                    time,
                                    max_edge,
                                    &|| cancelled_ref.load(std::sync::atomic::Ordering::Acquire),
                                    timeout,
                                );
                                done_ref.fetch_add(1, std::sync::atomic::Ordering::Release);
                                res
                            })
                        })
                        .collect();
                    // Poll the caller's `!Sync` cancel closure on the parent thread while the 4
                    // workers run so cancelling kills in-flight ffmpeg processes within ~15 ms!
                    while done_count.load(std::sync::atomic::Ordering::Acquire) < chunk_len {
                        if cancelled() {
                            cancelled_flag.store(true, std::sync::atomic::Ordering::Release);
                            break;
                        }
                        std::thread::sleep(SCRUB_POLL);
                    }
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join().unwrap_or_else(|_| {
                                Err(FrameError::Failed(PhoenixError::InvalidInput(
                                    "scrub frame thread panicked".into(),
                                )))
                            })
                        })
                        .collect()
                });
            if cancelled() {
                cancelled_flag.store(true, std::sync::atomic::Ordering::Release);
                return Err(cancelled_error());
            }
            for (offset, res) in results.into_iter().enumerate() {
                match res {
                    Ok(frame) => slots[chunk_start + offset] = Some(frame),
                    Err(FrameError::Cancelled) => return Err(cancelled_error()),
                    Err(FrameError::Spawn(error)) => return Err(error),
                    Err(FrameError::Failed(error)) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
        }
        if !slots.is_empty() && slots.iter().all(Option::is_none) {
            return Err(first_error.unwrap_or_else(|| {
                PhoenixError::InvalidInput("no frame could be decoded".into())
            }));
        }
        Ok(slots)
    }

    /// [`Self::extract_scrub_slots`] with every failed slot filled by the nearest decoded frame
    /// (see [`fill_gaps`]), so a partly decodable clip still scrubs across its whole length.
    pub fn extract_scrub_frames(
        &self,
        path: &Path,
        duration_ms: u64,
        count: usize,
        max_edge: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<ScrubFrame>> {
        let slots = self.extract_scrub_slots(path, duration_ms, count, max_edge, cancelled)?;
        if slots.is_empty() {
            return Ok(Vec::new());
        }
        fill_gaps(slots)
            .ok_or_else(|| PhoenixError::InvalidInput("no frame could be decoded".into()))
    }
}

/// Longest one scrub frame may take before its `ffmpeg` is killed.
const SCRUB_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest a whole scrub strip may take; frames not decoded by then stay empty.
const SCRUB_VIDEO_TIMEOUT: Duration = Duration::from_secs(12);
/// How often a running `ffmpeg` is checked for exit, cancel and timeout.
const SCRUB_POLL: Duration = Duration::from_millis(10);

fn cancelled_error() -> PhoenixError {
    PhoenixError::InvalidInput("scrub extraction canceled".into())
}

/// Why one scrub frame did not decode.
enum FrameError {
    Cancelled,
    /// The binary could not be started (a missing `ffmpeg` is [`PhoenixError::Unsupported`]).
    Spawn(PhoenixError),
    /// `ffmpeg` ran but produced no usable frame (error exit, empty or invalid output, timeout).
    Failed(PhoenixError),
}

impl FrameError {
    fn into_error(self) -> PhoenixError {
        match self {
            Self::Cancelled => cancelled_error(),
            Self::Spawn(error) | Self::Failed(error) => error,
        }
    }
}

/// How a child run by [`run_cancellable`] / [`run_cancellable_bounded`] ended.
enum RunOutcome {
    Done(std::process::Output),
    Cancelled,
    TimedOut,
    OutputTooLarge,
}

/// Runs `command` capturing stdout and stderr with default byte caps.
fn run_cancellable(
    command: Command,
    cancelled: &dyn Fn() -> bool,
    timeout: Duration,
) -> std::io::Result<RunOutcome> {
    run_cancellable_bounded(
        command,
        cancelled,
        timeout,
        DEFAULT_MAX_STDOUT_BYTES,
        DEFAULT_MAX_STDERR_BYTES,
    )
}

#[cfg(unix)]
#[allow(unsafe_code)]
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

pub(crate) fn terminate_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs `command` capturing stdout (capped at `max_stdout_bytes`) and stderr (capped at
/// `max_stderr_bytes`, draining any excess to avoid pipe deadlocks). Both pipes are drained on
/// their own threads, and the child is polled every [`SCRUB_POLL`]: when `cancelled` reports
/// `true`, `timeout` passes, or stdout exceeds `max_stdout_bytes`, the child process group is
/// killed and reaped before returning so neither the child nor any grandchild hangs the caller.
fn run_cancellable_bounded(
    mut command: Command,
    cancelled: &dyn Fn() -> bool,
    timeout: Duration,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
) -> std::io::Result<RunOutcome> {
    use std::io::Read;
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    const PIPE_CLEANUP_GRACE: Duration = Duration::from_millis(150);

    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    #[cfg(unix)]
    let child_pid = child.id();
    let stdout_overflow = Arc::new(AtomicBool::new(false));
    fn drain_capped<R: Read + Send + 'static>(
        pipe: Option<R>,
        limit: usize,
        overflow_flag: Option<Arc<AtomicBool>>,
    ) -> Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut pipe) = pipe {
                let mut chunk = [0u8; 64 * 1024];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            let remaining = limit.saturating_sub(buffer.len());
                            if remaining > 0 {
                                buffer.extend_from_slice(&chunk[..read.min(remaining)]);
                            }
                            if read > remaining
                                && let Some(ref flag) = overflow_flag
                            {
                                flag.store(true, Ordering::Release);
                                break;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            let _ = tx.send(buffer);
        });
        rx
    }
    let stdout_rx = drain_capped(
        child.stdout.take(),
        max_stdout_bytes,
        Some(Arc::clone(&stdout_overflow)),
    );
    let stderr_rx = drain_capped(child.stderr.take(), max_stderr_bytes, None);
    let deadline = Instant::now() + timeout;
    enum Stop {
        Exited(std::process::ExitStatus),
        Cancelled,
        TimedOut,
        OutputTooLarge,
        Failed(std::io::Error),
    }
    let stop = loop {
        if stdout_overflow.load(Ordering::Acquire) {
            break Stop::OutputTooLarge;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if stdout_overflow.load(Ordering::Acquire) {
                    break Stop::OutputTooLarge;
                }
                break Stop::Exited(status);
            }
            Ok(None) => {}
            Err(error) => break Stop::Failed(error),
        }
        if cancelled() {
            break Stop::Cancelled;
        }
        if Instant::now() >= deadline {
            break Stop::TimedOut;
        }
        std::thread::sleep(SCRUB_POLL);
    };
    if !matches!(stop, Stop::Exited(_)) {
        terminate_child_tree(&mut child);
        let grace_deadline = Instant::now() + PIPE_CLEANUP_GRACE;
        let _ = stdout_rx.recv_timeout(grace_deadline.saturating_duration_since(Instant::now()));
        let _ = stderr_rx.recv_timeout(grace_deadline.saturating_duration_since(Instant::now()));
        if stdout_overflow.load(Ordering::Acquire) {
            return Ok(RunOutcome::OutputTooLarge);
        }
        return match stop {
            Stop::Cancelled => Ok(RunOutcome::Cancelled),
            Stop::TimedOut => Ok(RunOutcome::TimedOut),
            Stop::OutputTooLarge => Ok(RunOutcome::OutputTooLarge),
            Stop::Failed(error) => Err(error),
            Stop::Exited(_) => unreachable!(),
        };
    }

    let status = match stop {
        Stop::Exited(status) => status,
        _ => unreachable!(),
    };
    let collect_deadline = deadline.max(Instant::now() + PIPE_CLEANUP_GRACE);
    let stdout =
        match stdout_rx.recv_timeout(collect_deadline.saturating_duration_since(Instant::now())) {
            Ok(bytes) => bytes,
            Err(RecvTimeoutError::Timeout) => {
                #[cfg(unix)]
                kill_process_group(child_pid);
                return Ok(RunOutcome::TimedOut);
            }
            Err(RecvTimeoutError::Disconnected) => Vec::new(),
        };
    let stderr =
        match stderr_rx.recv_timeout(collect_deadline.saturating_duration_since(Instant::now())) {
            Ok(bytes) => bytes,
            Err(RecvTimeoutError::Timeout) => {
                #[cfg(unix)]
                kill_process_group(child_pid);
                return Ok(RunOutcome::TimedOut);
            }
            Err(RecvTimeoutError::Disconnected) => Vec::new(),
        };
    if stdout_overflow.load(Ordering::Acquire) {
        return Ok(RunOutcome::OutputTooLarge);
    }
    Ok(RunOutcome::Done(std::process::Output {
        status,
        stdout,
        stderr,
    }))
}

/// Fills the `None` slots with the nearest decoded frame (the one before it, else the first
/// decoded one), so a partly decodable clip still scrubs across its whole length. `None` when
/// no slot decoded at all.
pub fn fill_gaps<T: Clone>(slots: Vec<Option<T>>) -> Option<Vec<T>> {
    let mut previous = slots.iter().flatten().next()?.clone();
    Some(
        slots
            .into_iter()
            .map(|slot| {
                if let Some(frame) = slot {
                    previous = frame.clone();
                    frame
                } else {
                    previous.clone()
                }
            })
            .collect(),
    )
}

/// One decoded still of a video scrub strip: straight-alpha RGBA8, rows top first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrubFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Quantizes a requested scrub timestamp `at_ms` to the nearest `bucket_ms` interval, clamped to
/// `[0, duration_ms]` when a positive duration is known (or a 24 h ceiling when unknown).
pub fn quantize_scrub_ms(at_ms: u64, duration_ms: Option<u64>, bucket_ms: u64) -> u64 {
    const UNKNOWN_DURATION_CAP_MS: u64 = 24 * 60 * 60 * 1_000;
    let max_ms = match duration_ms {
        Some(duration) if duration > 0 => duration,
        _ => UNKNOWN_DURATION_CAP_MS,
    };
    let clamped = at_ms.min(max_ms);
    if bucket_ms <= 1 {
        return clamped;
    }
    let rounded = (clamped.saturating_add(bucket_ms / 2) / bucket_ms).saturating_mul(bucket_ms);
    rounded.min(max_ms)
}

/// Sample times (seconds) of a `count`-frame scrub strip over a `duration_ms` clip: the middle
/// of each of `count` equal slices, so the first frame is not the (often black) start and the
/// last is never at the very end of the file, where seeking can fail.
pub fn scrub_times(duration_ms: u64, count: usize) -> Vec<f64> {
    if duration_ms == 0 || count == 0 {
        return Vec::new();
    }
    let duration = duration_ms as f64 / 1_000.0;
    (0..count)
        .map(|index| duration * (index as f64 + 0.5) / count as f64)
        .collect()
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

/// Resolves `name` next to `exe_dir` first, falling back to `name` on `PATH`.
fn resolve_program_beside(exe_dir: Option<&Path>, name: &str) -> OsString {
    if let Some(dir) = exe_dir {
        // Portable Linux packages use private names so an upgrade never replaces
        // a copy of ffmpeg that a user installed independently.
        #[cfg(target_os = "linux")]
        {
            let bundled = dir.join(format!("suzaku-{name}"));
            if is_executable_file(&bundled) {
                return bundled.into_os_string();
            }
        }
        let candidate = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if is_executable_file(&candidate) {
            return candidate.into_os_string();
        }
    }
    OsString::from(name)
}

/// Resolves `ffmpeg` next to the running executable first, then falls back to `PATH`.
pub fn resolve_ffmpeg_program() -> OsString {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    resolve_program_beside(exe_dir.as_deref(), "ffmpeg")
}

pub fn resolve_ffprobe_program() -> OsString {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    resolve_program_beside(exe_dir.as_deref(), "ffprobe")
}

fn probe_ffmpeg_program(program: &OsStr) -> bool {
    let mut command = Command::new(program);
    command.arg("-version").stdin(Stdio::null());
    hide_console_window(&mut command);
    matches!(
        run_cancellable_bounded(command, &|| false, Duration::from_secs(5), 64 * 1024, 4096),
        Ok(RunOutcome::Done(output)) if output.status.success()
    )
}

fn ffmpeg_available_with(
    cache: &std::sync::atomic::AtomicBool,
    probe: impl FnOnce() -> bool,
) -> bool {
    use std::sync::atomic::Ordering;
    if cache.load(Ordering::Acquire) {
        return true;
    }
    let found = probe();
    if found {
        cache.store(true, Ordering::Release);
    }
    found
}

/// Whether an `ffmpeg` binary can be started next to the running executable or from `PATH`.
///
/// Caches a positive result for the rest of the process, but re-probes when `ffmpeg` was
/// previously absent so installing it while the app is running takes effect without a restart.
pub fn ffmpeg_available() -> bool {
    use std::sync::atomic::AtomicBool;
    static AVAILABLE: AtomicBool = AtomicBool::new(false);
    ffmpeg_available_with(&AVAILABLE, || {
        probe_ffmpeg_program(&resolve_ffmpeg_program())
    })
}

/// Stops a GUI app's child process from flashing a console window on Windows.
fn hide_console_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

impl FfmpegVideoPipeline {
    fn run_bounded_tool(
        program: &OsStr,
        command: Command,
        timeout: Duration,
        max_stdout_bytes: usize,
        max_stderr_bytes: usize,
        label: &str,
        target: &Path,
    ) -> Result<std::process::Output> {
        match run_cancellable_bounded(
            command,
            &|| false,
            timeout,
            max_stdout_bytes,
            max_stderr_bytes,
        ) {
            Ok(RunOutcome::Done(output)) => Ok(output),
            Ok(RunOutcome::TimedOut) => Err(PhoenixError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "{label} timed out after {timeout:?} on {}",
                    target.display()
                ),
            ))),
            Ok(RunOutcome::OutputTooLarge) => Err(PhoenixError::Protocol(format!(
                "{label} output for {} exceeded {max_stdout_bytes} bytes",
                target.display()
            ))),
            Ok(RunOutcome::Cancelled) => Err(PhoenixError::InvalidInput(format!(
                "{label} canceled for {}",
                target.display()
            ))),
            Err(error) => Err(Self::spawn_error(program, error)),
        }
    }

    fn spawn_hls_stream(
        &self,
        input: &Path,
        output_dir: &Path,
        max_height: u32,
    ) -> Result<(HlsSessionSpec, Option<std::process::Child>)> {
        std::fs::create_dir_all(output_dir)?;
        let playlist_path = output_dir.join(HLS_PLAYLIST_FILE);
        let segment_pattern = output_dir.join("segment_%05d.ts");
        clear_stale_session(output_dir, &playlist_path)?;

        let mut command = self.ffmpeg_command();
        command
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(input)
            .arg("-map")
            .arg("0:v:0")
            .arg("-map")
            .arg("0:a?");
        if max_height > 0 {
            command
                .arg("-vf")
                .arg(format!("scale=w=-2:h='min(ih,{max_height})'"));
        }
        command
            .arg("-c:v")
            .arg("libx264")
            .arg("-preset")
            .arg("veryfast")
            .arg("-crf")
            .arg("23")
            .arg("-pix_fmt")
            .arg("yuv420p")
            .arg("-c:a")
            .arg("aac")
            .arg("-b:a")
            .arg("128k")
            .arg("-ac")
            .arg("2")
            .arg("-f")
            .arg("hls")
            .arg("-hls_time")
            .arg("4")
            .arg("-hls_list_size")
            .arg("0")
            .arg("-hls_playlist_type")
            .arg("event")
            .arg("-hls_segment_filename")
            .arg(&segment_pattern)
            .arg(&playlist_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = command
            .spawn()
            .map_err(|error| Self::spawn_error(&self.ffmpeg_program, error))?;

        let deadline = Instant::now() + HLS_PLAYLIST_TIMEOUT;
        let running_child = loop {
            if playlist_ready(&playlist_path) {
                break Some(child);
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    if playlist_ready(&playlist_path) {
                        break None;
                    }
                    return Err(PhoenixError::Protocol(format!(
                        "ffmpeg exited with {status} before writing the HLS playlist {}",
                        playlist_path.display()
                    )));
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(PhoenixError::Io(error));
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PhoenixError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "ffmpeg did not write the HLS playlist {} within {HLS_PLAYLIST_TIMEOUT:?}",
                        playlist_path.display()
                    ),
                )));
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        let spec = HlsSessionSpec {
            playlist_path,
            max_height,
            hw_accel: None,
        };
        Ok((spec, running_child))
    }

    /// Starts an HLS transcoding session and returns a droppable [`HlsSessionHandle`] that kills
    /// and reaps the `ffmpeg` segmenter when dropped or stopped.
    pub fn start_hls_stream_guarded(
        &self,
        input: &Path,
        output_dir: &Path,
        max_height: u32,
    ) -> Result<HlsSessionHandle> {
        let (spec, child) = self.spawn_hls_stream(input, output_dir, max_height)?;
        Ok(HlsSessionHandle { spec, child })
    }
}

impl VideoPipeline for FfmpegVideoPipeline {
    fn probe(&self, path: &Path) -> Result<VideoProbe> {
        let mut command = Command::new(&self.ffprobe_program);
        hide_console_window(&mut command);
        command
            .stdin(Stdio::null())
            .arg("-v")
            .arg("quiet")
            .arg("-print_format")
            .arg("json")
            .arg("-show_format")
            .arg("-show_streams")
            .arg(path);
        let output = Self::run_bounded_tool(
            &self.ffprobe_program,
            command,
            PROBE_TIMEOUT,
            MAX_PROBE_JSON_BYTES,
            FRAME_STDERR_CAP_BYTES,
            "ffprobe",
            path,
        )?;
        if !output.status.success() {
            return Err(PhoenixError::InvalidInput(format!(
                "ffprobe could not read {} ({}): {}",
                path.display(),
                output.status,
                stderr_snippet(&output.stderr)
            )));
        }
        let json = String::from_utf8(output.stdout).map_err(|error| {
            PhoenixError::Protocol(format!("ffprobe output is not valid UTF-8: {error}"))
        })?;
        parse_ffprobe_json(&json)
    }

    fn extract_poster_webp(&self, path: &Path, max_edge: u32) -> Result<Vec<u8>> {
        let max_edge = max_edge.max(1);
        let scale = format!(
            "scale='min(iw,{max_edge})':'min(ih,{max_edge})':force_original_aspect_ratio=decrease"
        );
        let mut command = self.ffmpeg_command();
        command
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-i")
            .arg(path)
            .arg("-frames:v")
            .arg("1")
            .arg("-vf")
            .arg(scale)
            .arg("-c:v")
            .arg("libwebp")
            .arg("-q:v")
            .arg("80")
            .arg("-f")
            .arg("webp")
            .arg("pipe:1");
        let output = Self::run_bounded_tool(
            &self.ffmpeg_program,
            command,
            POSTER_TIMEOUT,
            MAX_POSTER_WEBP_BYTES,
            FRAME_STDERR_CAP_BYTES,
            "ffmpeg poster extraction",
            path,
        )?;
        if !output.status.success() {
            return Err(PhoenixError::InvalidInput(format!(
                "ffmpeg could not extract a poster from {} ({}): {}",
                path.display(),
                output.status,
                stderr_snippet(&output.stderr)
            )));
        }
        if output.stdout.is_empty() {
            return Err(PhoenixError::Protocol(format!(
                "ffmpeg produced an empty WebP poster for {}",
                path.display()
            )));
        }
        Ok(output.stdout)
    }

    fn remux_faststart(&self, input: &Path, output: &Path) -> Result<()> {
        let timeout = remux_timeout_for_file(input);
        let mut command = self.ffmpeg_command();
        command
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(input)
            .arg("-map")
            .arg("0")
            .arg("-c")
            .arg("copy")
            .arg("-movflags")
            .arg("+faststart")
            .arg(output);
        let cleanup_partial = || {
            if output != input {
                let _ = remove_file_if_present(output);
            }
        };
        let result = match Self::run_bounded_tool(
            &self.ffmpeg_program,
            command,
            timeout,
            MAX_REMUX_STDOUT_BYTES,
            FRAME_STDERR_CAP_BYTES,
            "ffmpeg faststart remux",
            input,
        ) {
            Ok(out) => out,
            Err(err) => {
                cleanup_partial();
                return Err(err);
            }
        };
        if !result.status.success() {
            cleanup_partial();
            return Err(PhoenixError::InvalidInput(format!(
                "ffmpeg could not remux {} into {} ({}): {}",
                input.display(),
                output.display(),
                result.status,
                stderr_snippet(&result.stderr)
            )));
        }
        Ok(())
    }

    fn start_hls_stream(
        &self,
        input: &Path,
        output_dir: &Path,
        max_height: u32,
    ) -> Result<HlsSessionSpec> {
        let (spec, child) = self.spawn_hls_stream(input, output_dir, max_height)?;
        if let Some(mut child) = child {
            // The segmenter keeps running while clients play the stream; hand it to a
            // reaper thread so a finished process never lingers as a zombie.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Ok(spec)
    }
}

/// Remove outputs left by an earlier HLS session so startup cannot mistake a stale playlist
/// for one produced by this invocation.
fn clear_stale_session(output_dir: &Path, playlist_path: &Path) -> Result<()> {
    remove_file_if_present(playlist_path)?;
    for entry in std::fs::read_dir(output_dir)? {
        let path = entry?.path();
        let is_segment = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("segment_") && name.ends_with(".ts"));
        if is_segment {
            remove_file_if_present(&path)?;
        }
    }
    Ok(())
}

fn remove_file_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(PhoenixError::Io(error)),
    }
}

/// A playlist is only usable once ffmpeg has written its `#EXTM3U` header.
fn playlist_ready(path: &Path) -> bool {
    path.metadata().is_ok_and(|metadata| metadata.len() > 0)
}

/// Parse the JSON emitted by `ffprobe -print_format json -show_format -show_streams`.
///
/// Kept free of process spawning so the metadata mapping can be unit tested on machines
/// without FFmpeg installed.
pub fn parse_ffprobe_json(json: &str) -> Result<VideoProbe> {
    let root: Value = serde_json::from_str(json)
        .map_err(|error| PhoenixError::Protocol(format!("invalid ffprobe JSON: {error}")))?;
    let streams = root
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(|| PhoenixError::Protocol("ffprobe JSON has no `streams` array".into()))?;

    let video = streams
        .iter()
        .find(|stream| {
            stream.get("codec_type").and_then(Value::as_str) == Some("video")
                && !is_attached_picture(stream)
        })
        .ok_or_else(|| PhoenixError::InvalidInput("ffprobe JSON has no video stream".into()))?;

    let width = positive_u32(video, "width")
        .ok_or_else(|| PhoenixError::InvalidInput("ffprobe video stream has no width".into()))?;
    let height = positive_u32(video, "height")
        .ok_or_else(|| PhoenixError::InvalidInput("ffprobe video stream has no height".into()))?;
    let codec = video
        .get("codec_name")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let has_audio = streams
        .iter()
        .any(|stream| stream.get("codec_type").and_then(Value::as_str) == Some("audio"));

    let format = root.get("format");
    let duration_ms = format
        .and_then(extract_duration_ms)
        .or_else(|| extract_duration_ms(video))
        .unwrap_or(0);

    let format_name = format
        .and_then(|value| value.get("format_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let major_brand = format
        .and_then(|value| value.get("tags"))
        .and_then(|tags| tags.get("major_brand"))
        .and_then(Value::as_str);

    Ok(VideoProbe {
        width,
        height,
        duration_ms,
        codec,
        has_audio,
        faststart_ready: faststart_heuristic(format_name, major_brand),
    })
}

/// Container-level faststart heuristic used when only ffprobe metadata is available.
///
/// Containers that client players can begin streaming without a trailing index report `true`;
/// the MP4/MOV family is treated conservatively as `false` unless it uses a fragmented brand,
/// because a plain `moov` atom after `mdat` needs [`FfmpegVideoPipeline::remux_faststart`].
fn faststart_heuristic(format_name: &str, major_brand: Option<&str>) -> bool {
    let format_name = format_name.to_ascii_lowercase();
    if ["webm", "matroska", "mpegts", "ogg", "flv"]
        .iter()
        .any(|container| format_name.contains(container))
    {
        return true;
    }
    major_brand.is_some_and(|brand| {
        matches!(
            brand.to_ascii_lowercase().as_str(),
            "iso5" | "iso6" | "msdh" | "msix"
        )
    })
}

fn is_attached_picture(stream: &Value) -> bool {
    stream
        .get("disposition")
        .and_then(|disposition| disposition.get("attached_pic"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        == 1
}

fn positive_u32(value: &Value, field: &str) -> Option<u32> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .and_then(|number| u32::try_from(number).ok())
        .filter(|number| *number > 0)
}

/// Duration in milliseconds from a stream/format object, falling back to a Matroska-style
/// `DURATION` tag (`HH:MM:SS.nnnnnnnnn`).
fn extract_duration_ms(value: &Value) -> Option<u64> {
    let direct = value
        .get("duration")
        .and_then(parse_seconds)
        .and_then(seconds_to_ms);
    if direct.is_some() {
        return direct;
    }
    value
        .get("tags")
        .and_then(|tags| tags.get("DURATION"))
        .and_then(Value::as_str)
        .and_then(parse_clock)
}

fn parse_seconds(value: &Value) -> Option<f64> {
    match value {
        Value::String(text) => text.trim().parse::<f64>().ok(),
        Value::Number(number) => number.as_f64(),
        _ => None,
    }
}

fn parse_clock(text: &str) -> Option<u64> {
    let mut seconds = 0.0_f64;
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    for part in parts {
        let value = part.parse::<f64>().ok()?;
        seconds = seconds * 60.0 + value;
    }
    seconds_to_ms(seconds)
}

fn seconds_to_ms(seconds: f64) -> Option<u64> {
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Some((seconds * 1000.0).round() as u64)
}

fn stderr_snippet(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "no stderr output".to_string();
    }
    if trimmed.chars().count() <= STDERR_CHARS {
        trimmed.to_string()
    } else {
        let truncated: String = trimmed.chars().take(STDERR_CHARS).collect();
        format!("{truncated}…")
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use super::*;

    const MP4_PROBE: &str = r#"{
        "streams": [
            {
                "index": 0,
                "codec_name": "h264",
                "codec_type": "video",
                "width": 1920,
                "height": 1080,
                "duration": "12.345000",
                "disposition": { "attached_pic": 0 }
            },
            {
                "index": 1,
                "codec_name": "aac",
                "codec_type": "audio",
                "duration": "12.345000"
            }
        ],
        "format": {
            "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
            "duration": "12.345000",
            "tags": { "major_brand": "isom" }
        }
    }"#;

    const WEBM_PROBE: &str = r#"{
        "streams": [
            {
                "codec_name": "vp9",
                "codec_type": "video",
                "width": 640,
                "height": 360,
                "tags": { "DURATION": "00:00:05.500000000" }
            }
        ],
        "format": {
            "format_name": "matroska,webm",
            "tags": {}
        }
    }"#;

    const FRAGMENTED_MP4_PROBE: &str = r#"{
        "streams": [
            { "codec_name": "h264", "codec_type": "video", "width": 1280, "height": 720 }
        ],
        "format": {
            "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
            "duration": "3.000000",
            "tags": { "major_brand": "iso5" }
        }
    }"#;

    const COVER_ART_PROBE: &str = r#"{
        "streams": [
            {
                "codec_name": "mjpeg",
                "codec_type": "video",
                "width": 600,
                "height": 600,
                "disposition": { "attached_pic": 1 }
            },
            { "codec_name": "mp3", "codec_type": "audio" }
        ],
        "format": { "format_name": "mp3", "duration": "180.000000" }
    }"#;

    #[test]
    fn parses_mp4_probe_with_video_and_audio() {
        let probe = parse_ffprobe_json(MP4_PROBE).expect("valid probe JSON");
        assert_eq!(
            probe,
            VideoProbe {
                width: 1920,
                height: 1080,
                duration_ms: 12_345,
                codec: "h264".to_string(),
                has_audio: true,
                faststart_ready: false,
            }
        );
    }

    #[test]
    fn parses_webm_duration_tag_and_streamable_container() {
        let probe = parse_ffprobe_json(WEBM_PROBE).expect("valid probe JSON");
        assert_eq!(probe.width, 640);
        assert_eq!(probe.height, 360);
        assert_eq!(probe.duration_ms, 5_500);
        assert_eq!(probe.codec, "vp9");
        assert!(!probe.has_audio);
        assert!(probe.faststart_ready);
    }

    #[test]
    fn fragmented_mp4_is_faststart_ready() {
        let probe = parse_ffprobe_json(FRAGMENTED_MP4_PROBE).expect("valid probe JSON");
        assert!(probe.faststart_ready);
        assert_eq!(probe.duration_ms, 3_000);
    }

    #[test]
    fn skips_attached_picture_streams() {
        let error = parse_ffprobe_json(COVER_ART_PROBE).expect_err("cover art is not a video");
        assert!(
            matches!(error, PhoenixError::InvalidInput(message) if message.contains("video stream"))
        );
    }

    #[test]
    fn rejects_malformed_json() {
        let error = parse_ffprobe_json("{ not json").expect_err("malformed JSON must fail");
        assert!(matches!(error, PhoenixError::Protocol(_)));
    }

    #[test]
    fn rejects_json_without_streams() {
        let error = parse_ffprobe_json(r#"{"format":{}}"#).expect_err("streams are required");
        assert!(matches!(error, PhoenixError::Protocol(message) if message.contains("streams")));
    }

    #[test]
    fn rejects_video_stream_without_dimensions() {
        let error = parse_ffprobe_json(
            r#"{"streams":[{"codec_type":"video","codec_name":"h264"}],"format":{}}"#,
        )
        .expect_err("dimensions are required");
        assert!(matches!(error, PhoenixError::InvalidInput(message) if message.contains("width")));
    }

    #[test]
    fn missing_ffprobe_binary_is_unsupported() {
        let pipeline =
            FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), missing_binary("ffmpeg"));
        let error = pipeline
            .probe(Path::new("library/clip.mp4"))
            .expect_err("missing binary must not panic");
        assert!(
            matches!(&error, PhoenixError::Unsupported(message) if message.contains("not found on PATH")),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn missing_ffmpeg_binary_is_unsupported() {
        let pipeline =
            FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), missing_binary("ffmpeg"));
        let temp = tempfile::tempdir().expect("tempdir");
        let input = temp.path().join("clip.mp4");
        let output = temp.path().join("faststart.mp4");
        let error = pipeline
            .remux_faststart(&input, &output)
            .expect_err("missing binary must not panic");
        assert!(matches!(error, PhoenixError::Unsupported(_)));
        assert!(!output.exists());
    }

    #[test]
    fn real_probe_reads_generated_clip() {
        let Some(temp) = generated_clip() else {
            return;
        };
        let probe = FfmpegVideoPipeline::new()
            .probe(&temp.path().join("clip.mp4"))
            .expect("probe generated clip");
        assert_eq!((probe.width, probe.height), (160, 120));
        assert_eq!(probe.codec, "h264");
        assert!(!probe.has_audio);
        assert!(
            (900..=1_200).contains(&probe.duration_ms),
            "unexpected duration: {}",
            probe.duration_ms
        );
    }

    #[test]
    fn real_poster_is_scaled_webp() {
        let Some(temp) = generated_clip() else {
            return;
        };
        if !ffmpeg_has_encoder("libwebp") {
            eprintln!("skipping: this ffmpeg build has no libwebp encoder");
            return;
        }
        let bytes = FfmpegVideoPipeline::new()
            .extract_poster_webp(&temp.path().join("clip.mp4"), 64)
            .expect("extract poster");
        assert!(bytes.len() > 12);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");
        let image = image::load_from_memory(&bytes).expect("decode WebP poster");
        assert!(image.width() <= 64 && image.height() <= 64);
        assert_eq!((image.width(), image.height()), (64, 48));
    }

    #[test]
    fn real_remux_produces_playable_copy() {
        let Some(temp) = generated_clip() else {
            return;
        };
        let pipeline = FfmpegVideoPipeline::new();
        let input = temp.path().join("clip.mp4");
        let output = temp.path().join("faststart.mp4");
        pipeline
            .remux_faststart(&input, &output)
            .expect("remux with faststart");
        assert!(output.exists());
        let probe = pipeline.probe(&output).expect("probe remuxed clip");
        assert_eq!(probe.width, 160);
        assert!(probe.duration_ms > 0);
    }

    #[test]
    fn real_hls_stream_writes_playlist_and_segments() {
        let Some(temp) = generated_clip() else {
            return;
        };
        let output_dir = temp.path().join("hls");
        let spec = FfmpegVideoPipeline::new()
            .start_hls_stream(&temp.path().join("clip.mp4"), &output_dir, 96)
            .expect("start HLS segmenter");
        assert_eq!(spec.max_height, 96);
        assert_eq!(spec.playlist_path, output_dir.join("index.m3u8"));
        let playlist = std::fs::read_to_string(&spec.playlist_path).expect("read playlist");
        assert!(playlist.starts_with("#EXTM3U"));

        let deadline = Instant::now() + Duration::from_secs(15);
        let has_segment = || {
            std::fs::read_dir(&output_dir)
                .map(|entries| {
                    entries
                        .filter_map(|entry| entry.ok())
                        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "ts"))
                })
                .unwrap_or(false)
        };
        while !has_segment() {
            assert!(
                Instant::now() < deadline,
                "ffmpeg wrote no HLS segments into {}",
                output_dir.display()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn hls_restart_clears_stale_playlist_and_reports_failure() {
        let Some(temp) = generated_clip() else {
            return;
        };
        let pipeline = FfmpegVideoPipeline::new();
        let output_dir = temp.path().join("hls-restart");
        let first = pipeline
            .start_hls_stream(&temp.path().join("clip.mp4"), &output_dir, 96)
            .expect("first HLS session");
        assert_eq!(first.playlist_path, output_dir.join("index.m3u8"));

        let deadline = Instant::now() + Duration::from_secs(15);
        while !std::fs::read_to_string(&first.playlist_path)
            .is_ok_and(|playlist| playlist.contains("#EXT-X-ENDLIST"))
        {
            assert!(
                Instant::now() < deadline,
                "first HLS session did not finish within the timeout"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        let error = pipeline
            .start_hls_stream(&temp.path().join("missing.mp4"), &output_dir, 96)
            .expect_err("a stale playlist must not mask a failed restart");
        assert!(matches!(error, PhoenixError::Protocol(_)));
        assert!(!first.playlist_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn start_hls_stream_guarded_kills_running_process_on_drop() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let fake_ffmpeg = dir.path().join("fake-ffmpeg.sh");
        let pid_file = dir.path().join("child.pid");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\n\
                 for arg in \"$@\"; do last=\"$arg\"; done\n\
                 echo $$ > '{}'\n\
                 printf '#EXTM3U\\n' > \"$last\"\n\
                 exec sleep 30\n",
                pid_file.display()
            ),
        )
        .expect("write fake ffmpeg");
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");

        let pipeline = FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), &fake_ffmpeg);
        let out_dir = dir.path().join("hls-guarded");
        let mut handle = pipeline
            .start_hls_stream_guarded(&dir.path().join("in.mp4"), &out_dir, 720)
            .expect("start guarded hls");
        assert_eq!(handle.spec().playlist_path, out_dir.join("index.m3u8"));
        assert!(handle.is_running());

        let child_pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("read pid")
            .trim()
            .parse()
            .expect("parse pid");

        drop(handle);
        // After dropping `HlsSessionHandle`, the child has been killed and reaped.
        let status = Command::new("kill")
            .args(["-0", &child_pid.to_string()])
            .status()
            .expect("kill -0");
        assert!(!status.success(), "dropped HLS handle must terminate child");
    }

    #[cfg(unix)]
    #[test]
    fn run_cancellable_bounded_timeout_kills_grandchild_without_hanging() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 6 & wait"]).stdin(Stdio::null());
        let started = Instant::now();
        let outcome =
            run_cancellable_bounded(command, &|| false, Duration::from_millis(500), 4096, 4096)
                .expect("run command");
        assert!(matches!(outcome, RunOutcome::TimedOut));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must not block waiting on grandchild: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn remux_timeout_scales_with_file_size_and_caps() {
        assert_eq!(remux_timeout_for_bytes(0), Duration::from_secs(120));
        assert_eq!(
            remux_timeout_for_bytes(500 * 1024 * 1024),
            Duration::from_secs(120)
        );
        assert_eq!(
            remux_timeout_for_bytes(4 * 1024 * 1024 * 1024),
            Duration::from_secs(240)
        );
        assert_eq!(
            remux_timeout_for_bytes(200 * 1024 * 1024 * 1024),
            REMUX_MAX_TIMEOUT
        );
    }

    #[cfg(unix)]
    #[test]
    fn remux_faststart_deletes_partial_output_on_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let fake_ffmpeg = dir.path().join("fail-remux.sh");
        std::fs::write(
            &fake_ffmpeg,
            "#!/bin/sh\n\
             for arg in \"$@\"; do last=\"$arg\"; done\n\
             printf 'partial-bytes' > \"$last\"\n\
             exit 1\n",
        )
        .expect("write script");
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");

        let input = dir.path().join("in.mp4");
        let output = dir.path().join("out.mp4");
        std::fs::write(&input, b"input").expect("write input");

        let pipeline = FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), &fake_ffmpeg);
        let err = pipeline
            .remux_faststart(&input, &output)
            .expect_err("failing ffmpeg must error");
        assert!(matches!(err, PhoenixError::InvalidInput(_)));
        assert!(
            !output.exists(),
            "partial remux output must be cleaned up on failure"
        );
        assert!(input.exists(), "input file must remain untouched");
    }

    #[test]
    fn scrub_times_take_the_middle_of_equal_slices() {
        assert!(scrub_times(0, 16).is_empty());
        assert!(scrub_times(10_000, 0).is_empty());
        let times = scrub_times(16_000, 16);
        assert_eq!(times.len(), 16);
        assert!(
            (times[0] - 0.5).abs() < 1e-9,
            "first frame is not the start: {}",
            times[0]
        );
        assert!(
            (times[15] - 15.5).abs() < 1e-9,
            "last frame is inside the clip: {}",
            times[15]
        );
        assert!(
            times.windows(2).all(|w| (w[1] - w[0] - 1.0).abs() < 1e-9),
            "evenly spaced"
        );
        assert!(times.iter().all(|t| *t < 16.0));
    }

    #[test]
    fn scrub_extraction_without_ffmpeg_is_unsupported_not_a_crash() {
        let pipeline =
            FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), missing_binary("ffmpeg"));
        let error = pipeline
            .extract_scrub_frames(Path::new("clip.mp4"), 5_000, 4, 160, &|| false)
            .expect_err("a missing binary must not panic");
        assert!(matches!(error, PhoenixError::Unsupported(_)));
    }

    #[test]
    fn scrub_extraction_stops_when_cancelled_before_spawning_anything() {
        let pipeline =
            FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), missing_binary("ffmpeg"));
        let error = pipeline
            .extract_scrub_frames(Path::new("clip.mp4"), 5_000, 4, 160, &|| true)
            .expect_err("cancelled");
        assert!(
            matches!(error, PhoenixError::InvalidInput(_)),
            "cancel wins over the missing binary: {error:?}"
        );
    }

    #[test]
    fn real_scrub_frames_are_scaled_rgba_stills() {
        let Some(temp) = generated_clip() else {
            return;
        };
        let frames = FfmpegVideoPipeline::new()
            .extract_scrub_frames(&temp.path().join("clip.mp4"), 1_000, 4, 64, &|| false)
            .expect("extract scrub frames");
        assert_eq!(frames.len(), 4);
        for frame in &frames {
            assert_eq!((frame.width, frame.height), (64, 48));
            assert_eq!(frame.rgba.len(), 64 * 48 * 4);
        }
        // The test pattern animates, so frames from different times differ.
        assert_ne!(frames[0].rgba, frames[3].rgba);
        // A cancel between frames stops the run.
        let calls = std::cell::Cell::new(0);
        let error = FfmpegVideoPipeline::new()
            .extract_scrub_frames(&temp.path().join("clip.mp4"), 1_000, 4, 64, &|| {
                calls.set(calls.get() + 1);
                calls.get() > 2
            })
            .expect_err("cancelled mid-way");
        assert!(matches!(error, PhoenixError::InvalidInput(_)));
    }

    #[cfg(unix)]
    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    #[cfg(unix)]
    #[test]
    fn a_child_filling_both_pipes_never_deadlocks_the_capture() {
        let started = Instant::now();
        let outcome = run_cancellable(
            shell("head -c 3000000 /dev/zero; head -c 3000000 /dev/zero >&2"),
            &|| false,
            Duration::from_secs(30),
        )
        .expect("spawn");
        let RunOutcome::Done(output) = outcome else {
            panic!("the child finishes on its own");
        };
        assert!(output.status.success());
        assert_eq!(
            (output.stdout.len(), output.stderr.len()),
            (3_000_000, 3_000_000)
        );
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[cfg(unix)]
    #[test]
    fn a_stuck_child_is_killed_and_reaped_on_timeout_and_on_cancel() {
        // Timeout: `sleep 30` must not outlive a 150 ms budget.
        let started = Instant::now();
        let outcome = run_cancellable(
            shell("echo $$ > /dev/null; exec sleep 30"),
            &|| false,
            Duration::from_millis(150),
        )
        .expect("spawn");
        assert!(matches!(outcome, RunOutcome::TimedOut));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "returned promptly"
        );

        // Cancel: flips after a few polls and wins over a far-off deadline.
        let polls = std::cell::Cell::new(0u32);
        let started = Instant::now();
        let outcome = run_cancellable(
            shell("exec sleep 30"),
            &|| {
                polls.set(polls.get() + 1);
                polls.get() > 5
            },
            Duration::from_secs(60),
        )
        .expect("spawn");
        assert!(matches!(outcome, RunOutcome::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn a_fake_ffmpeg_that_hangs_makes_a_frame_fail_instead_of_hanging_the_strip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let script = temp.path().join("ffmpeg");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").expect("write script");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let pipeline = FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), &script);
        let started = Instant::now();
        let error = pipeline
            .extract_scrub_frame_with(
                Path::new("clip.mp4"),
                1.0,
                64,
                &|| false,
                Duration::from_millis(200),
            )
            .expect_err("times out");
        assert!(matches!(error, FrameError::Failed(_)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn quantize_scrub_ms_buckets_and_clamps() {
        assert_eq!(quantize_scrub_ms(0, Some(10_500), 1_000), 0);
        assert_eq!(quantize_scrub_ms(499, Some(10_500), 1_000), 0);
        assert_eq!(quantize_scrub_ms(500, Some(10_500), 1_000), 1_000);
        assert_eq!(quantize_scrub_ms(1_499, Some(10_500), 1_000), 1_000);
        assert_eq!(quantize_scrub_ms(1_500, Some(10_500), 1_000), 2_000);
        assert_eq!(quantize_scrub_ms(10_200, Some(10_500), 1_000), 10_000);
        assert_eq!(quantize_scrub_ms(99_999, Some(10_500), 1_000), 10_500);
        assert_eq!(quantize_scrub_ms(1_600, None, 2_000), 2_000);
        assert_eq!(quantize_scrub_ms(1_600, Some(0), 1_000), 2_000);
        assert_eq!(quantize_scrub_ms(1_234, Some(5_000), 0), 1_234);
    }

    #[test]
    fn frame_extract_rejects_invalid_timestamps() {
        let pipeline =
            FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), missing_binary("ffmpeg"));
        for bad in [-0.001, -10.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let jpeg_err = pipeline
                .extract_frame_jpeg(Path::new("clip.mp4"), bad, 320, Duration::from_secs(2))
                .expect_err("invalid jpeg timestamp");
            assert!(
                matches!(jpeg_err, PhoenixError::InvalidInput(_)),
                "bad={bad}: {jpeg_err:?}"
            );
            let png_err = pipeline
                .extract_frame_png(Path::new("clip.mp4"), bad, Duration::from_secs(2))
                .expect_err("invalid png timestamp");
            assert!(
                matches!(png_err, PhoenixError::InvalidInput(_)),
                "bad={bad}: {png_err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn frame_extract_cancels_hanging_child_and_caps_oversized_stdout() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        // Cancel stops a hanging fake ffmpeg promptly.
        let temp = tempfile::tempdir().expect("tempdir");
        let hang_script = temp.path().join("ffmpeg-hang");
        std::fs::write(&hang_script, "#!/bin/sh\nexec sleep 30\n").expect("write hang script");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hang_script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let flag = Arc::new(AtomicBool::new(false));
        let flip = Arc::clone(&flag);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            flip.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let pipeline = FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), &hang_script);
        let err = pipeline
            .extract_frame_jpeg_cancellable(
                Path::new("clip.mp4"),
                1.0,
                320,
                Duration::from_secs(30),
                &|| flag.load(Ordering::Acquire),
            )
            .expect_err("cancelled");
        flipper.join().expect("join flipper");
        assert!(matches!(err, PhoenixError::InvalidInput(_)));
        assert!(started.elapsed() < Duration::from_secs(5));

        // Oversized stdout is rejected and the producing child is killed without buffering unbounded bytes.
        let started = Instant::now();
        let outcome = run_cancellable_bounded(
            shell("head -c 2000000 /dev/zero"),
            &|| false,
            Duration::from_secs(10),
            64 * 1024,
            16 * 1024,
        )
        .expect("spawn");
        assert!(matches!(outcome, RunOutcome::OutputTooLarge));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn frame_extract_without_ffmpeg_is_unsupported() {
        let pipeline =
            FfmpegVideoPipeline::with_programs(missing_binary("ffprobe"), missing_binary("ffmpeg"));
        let jpeg_err = pipeline
            .extract_frame_jpeg(Path::new("clip.mp4"), 0.5, 320, Duration::from_secs(2))
            .expect_err("missing ffmpeg");
        assert!(matches!(jpeg_err, PhoenixError::Unsupported(_)));
        let png_err = pipeline
            .extract_frame_png(Path::new("clip.mp4"), 0.5, Duration::from_secs(2))
            .expect_err("missing ffmpeg");
        assert!(matches!(png_err, PhoenixError::Unsupported(_)));
    }

    #[test]
    fn real_frame_jpeg_and_png_extract_clean_frames() {
        let Some(temp) = generated_clip() else {
            return;
        };
        let clip = temp.path().join("clip.mp4");
        let pipeline = FfmpegVideoPipeline::new();

        let jpeg = pipeline
            .extract_frame_jpeg(&clip, 0.25, 80, Duration::from_secs(5))
            .expect("extract scrub jpeg");
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
        let decoded_jpeg = image::load_from_memory(&jpeg).expect("decode jpeg");
        assert_eq!((decoded_jpeg.width(), decoded_jpeg.height()), (80, 60));

        // Seeking right at/past clip end falls back cleanly to tail frame.
        let tail_jpeg = pipeline
            .extract_frame_jpeg(&clip, 5.0, 80, Duration::from_secs(5))
            .expect("extract tail jpeg");
        assert!(tail_jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));

        let png = pipeline
            .extract_frame_png(&clip, 0.5, Duration::from_secs(10))
            .expect("extract full png");
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
        let decoded_png = image::load_from_memory(&png).expect("decode png");
        assert_eq!((decoded_png.width(), decoded_png.height()), (160, 120));
    }

    #[test]
    fn gaps_take_the_nearest_earlier_frame_then_the_first_decoded_one() {
        assert_eq!(
            fill_gaps(vec![None, Some(1), None, Some(2), None]),
            Some(vec![1, 1, 1, 2, 2])
        );
        assert_eq!(fill_gaps::<u8>(vec![None, None]), None);
        assert_eq!(fill_gaps::<u8>(Vec::new()), None);
    }

    fn missing_binary(name: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!(r"C:\phoenix-missing-binaries\{name}.exe"))
        } else {
            PathBuf::from(format!("/nonexistent/phoenix-missing-binaries/{name}"))
        }
    }

    fn ffmpeg_available() -> bool {
        ["ffprobe", "ffmpeg"].iter().all(|program| {
            Command::new(program)
                .arg("-version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
    }

    /// Whether the `ffmpeg` on PATH lists `name` among its encoders.
    fn ffmpeg_has_encoder(name: &str) -> bool {
        Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .any(|word| word == name)
            })
    }

    /// Generate a tiny 160x120 H.264 clip when FFmpeg is installed; `None` otherwise.
    fn generated_clip() -> Option<tempfile::TempDir> {
        if !ffmpeg_available() {
            eprintln!("skipping: ffmpeg/ffprobe not available on PATH");
            return None;
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let status = Command::new("ffmpeg")
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-f")
            .arg("lavfi")
            .arg("-i")
            .arg("testsrc=size=160x120:rate=25")
            .arg("-t")
            .arg("1")
            .arg("-c:v")
            .arg("libx264")
            .arg("-pix_fmt")
            .arg("yuv420p")
            .arg(temp.path().join("clip.mp4"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("spawn ffmpeg");
        if !status.success() {
            eprintln!("skipping: ffmpeg could not encode the sample clip (libx264 missing?)");
            return None;
        }
        Some(temp)
    }

    #[test]
    fn resolve_program_beside_prefers_sibling_executable_over_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        // Missing sibling falls back to bare name on PATH.
        assert_eq!(
            resolve_program_beside(Some(temp.path()), "ffmpeg"),
            OsString::from("ffmpeg")
        );

        let candidate = temp
            .path()
            .join(format!("ffmpeg{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&candidate, b"#!/bin/sh\nexit 0\n").expect("write stub");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Non-executable regular file is ignored and falls back to PATH.
            std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o644))
                .expect("chmod 644");
            assert_eq!(
                resolve_program_beside(Some(temp.path()), "ffmpeg"),
                OsString::from("ffmpeg")
            );
            std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
        }

        assert_eq!(
            resolve_program_beside(Some(temp.path()), "ffmpeg"),
            candidate.as_os_str()
        );
        #[cfg(target_os = "linux")]
        for name in ["ffmpeg", "ffprobe"] {
            let private = temp.path().join(format!("suzaku-{name}"));
            std::fs::copy(&candidate, &private).unwrap();
            assert_eq!(
                resolve_program_beside(Some(temp.path()), name),
                private.as_os_str()
            );
        }
    }

    #[test]
    fn ffmpeg_available_rechecks_after_absence_and_caches_once_found() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let cache = AtomicBool::new(false);
        let probes = AtomicUsize::new(0);

        assert!(!ffmpeg_available_with(&cache, || {
            probes.fetch_add(1, Ordering::SeqCst);
            false
        }));
        assert!(!ffmpeg_available_with(&cache, || {
            probes.fetch_add(1, Ordering::SeqCst);
            false
        }));
        assert_eq!(
            probes.load(Ordering::SeqCst),
            2,
            "absent ffmpeg must be re-probed"
        );

        assert!(ffmpeg_available_with(&cache, || {
            probes.fetch_add(1, Ordering::SeqCst);
            true
        }));
        assert!(ffmpeg_available_with(&cache, || {
            probes.fetch_add(1, Ordering::SeqCst);
            panic!("positive result should be cached without re-probing")
        }));
        assert_eq!(probes.load(Ordering::SeqCst), 3);
    }
}
