//! Lightweight video signature extraction (`dHash @ 2 fps`, scene cuts + motion `@ 10 fps`,
//! optional mono audio RMS `@ 20 Hz`) and Stage 2/3 matching algorithms.

use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use phoenix_core::{PhoenixError, Result};

use crate::video::FfmpegVideoPipeline;

/// Raw grayscale frame dimensions emitted by the single video `ffmpeg` pass.
const SIG_W: usize = 36;
const SIG_H: usize = 20;
const FRAME_BYTES: usize = SIG_W * SIG_H;
/// Maximum video pass runtime (bounded so corrupt inputs never hang a worker).
const SIG_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum audio pass runtime.
const AUDIO_TIMEOUT: Duration = Duration::from_secs(60);
/// Hard cap on frames decoded per video (4 hours @ 10 fps = 144,000 frames).
const MAX_VIDEO_FRAMES: usize = 144_000;
/// Hard cap on 20 Hz audio samples (4 hours @ 20 Hz = 288,000 buckets).
const MAX_AUDIO_BUCKETS: usize = 288_000;

/// Compact audiovisual signature cached in `funscript_video_sigs`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoSignature {
    pub duration_ms: u64,
    /// Horizontal `9×8` 64-bit dHashes sampled at 2 fps (one per 500 ms).
    pub dhash_2fps: Vec<u64>,
    /// Scene cut / black-fade / audio-silence seam weights at 10 fps (`0..=255`).
    pub cuts_10fps: Vec<u8>,
    /// Clamped visual motion envelope at 10 fps (`0..=255`).
    pub motion_10fps: Vec<u8>,
    /// Optional 20 Hz mono audio RMS envelope (`0..=255`).
    pub audio_20hz: Vec<u8>,
}

/// Packs little-endian `u64` dHashes into a BLOB for SQLite storage.
pub fn pack_dhashes(hashes: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(hashes.len() * 8);
    for &h in hashes {
        out.extend_from_slice(&h.to_le_bytes());
    }
    out
}

/// Unpacks little-endian `u64` dHashes from a SQLite BLOB.
pub fn unpack_dhashes(blob: &[u8]) -> Vec<u64> {
    blob.as_chunks::<8>()
        .0
        .iter()
        .copied()
        .map(u64::from_le_bytes)
        .collect()
}

/// Computes a 64-bit horizontal `9×8` dHash from a `36×20` grayscale frame.
pub fn frame_36x20_dhash(frame: &[u8]) -> u64 {
    debug_assert_eq!(frame.len(), FRAME_BYTES);
    let mut grid = [0u16; 9 * 8];
    for gy in 0..8 {
        let y0 = gy * SIG_H / 8;
        let y1 = ((gy + 1) * SIG_H / 8).max(y0 + 1).min(SIG_H);
        for gx in 0..9 {
            let x0 = gx * SIG_W / 9;
            let x1 = ((gx + 1) * SIG_W / 9).max(x0 + 1).min(SIG_W);
            let mut sum = 0u32;
            let mut cnt = 0u32;
            for y in y0..y1 {
                let row_off = y * SIG_W;
                for x in x0..x1 {
                    sum += u32::from(frame[row_off + x]);
                    cnt += 1;
                }
            }
            grid[gy * 9 + gx] = (sum / cnt.max(1)) as u16;
        }
    }
    let mut hash = 0u64;
    let mut bit = 0u32;
    for gy in 0..8 {
        for gx in 0..8 {
            if grid[gy * 9 + gx] < grid[gy * 9 + gx + 1] {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash
}

/// Spawns a watchdog thread that owns `child`, waits for `reader_done`, or kills & reaps `child`
/// promptly when `cancel` fires or `timeout` elapses — unblocking any stalled `stdout.read`.
struct ChildWatchdog {
    reader_done: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ChildWatchdog {
    fn spawn(mut child: std::process::Child, timeout: Duration, cancel: Arc<AtomicBool>) -> Self {
        let reader_done = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let done_clone = Arc::clone(&reader_done);
        let timed_out_clone = Arc::clone(&timed_out);
        let deadline = Instant::now() + timeout;
        let handle = std::thread::spawn(move || {
            loop {
                if done_clone.load(Ordering::Acquire) {
                    crate::video::terminate_child_tree(&mut child);
                    return;
                }
                if cancel.load(Ordering::Acquire) {
                    crate::video::terminate_child_tree(&mut child);
                    return;
                }
                if Instant::now() >= deadline {
                    timed_out_clone.store(true, Ordering::Release);
                    crate::video::terminate_child_tree(&mut child);
                    return;
                }
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                    Err(_) => {
                        crate::video::terminate_child_tree(&mut child);
                        return;
                    }
                }
            }
        });
        Self {
            reader_done,
            timed_out,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> bool {
        self.reader_done.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.timed_out.load(Ordering::Acquire)
    }
}

impl Drop for ChildWatchdog {
    fn drop(&mut self) {
        self.reader_done.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Extracts a [`VideoSignature`] using one single `36×20 @ 10 fps` grayscale `ffmpeg` pipe
/// (computing both 2 fps dHashes and 10 fps cuts/motion) plus an optional `1 kHz` mono audio pipe.
pub fn extract_video_signature(
    pipeline: &FfmpegVideoPipeline,
    path: &Path,
    duration_ms: u64,
    try_audio: bool,
    cancel: &Arc<AtomicBool>,
) -> Result<VideoSignature> {
    extract_video_signature_with_timeouts(
        pipeline,
        path,
        duration_ms,
        try_audio,
        SIG_TIMEOUT,
        AUDIO_TIMEOUT,
        cancel,
    )
}

pub(crate) fn extract_video_signature_with_timeouts(
    pipeline: &FfmpegVideoPipeline,
    path: &Path,
    duration_ms: u64,
    try_audio: bool,
    video_timeout: Duration,
    audio_timeout: Duration,
    cancel: &Arc<AtomicBool>,
) -> Result<VideoSignature> {
    if cancel.load(Ordering::Acquire) {
        return Err(PhoenixError::Io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "signature extraction cancelled",
        )));
    }
    let mut cmd = pipeline.ffmpeg_command();
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(path)
        .arg("-an")
        .arg("-sn")
        .arg("-dn")
        .arg("-vf")
        .arg(format!(
            "fps=10,scale={SIG_W}:{SIG_H}:flags=area,format=gray"
        ))
        .arg("-f")
        .arg("rawvideo")
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| FfmpegVideoPipeline::spawn_error_pub(pipeline.ffmpeg_program(), e))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| PhoenixError::Protocol("ffmpeg video stdout pipe missing".into()))?;

    let watchdog = ChildWatchdog::spawn(child, video_timeout, Arc::clone(cancel));

    let mut dhash_2fps = Vec::new();
    let mut cuts_10fps = Vec::new();
    let mut motion_10fps = Vec::new();
    let mut prev = [0u8; FRAME_BYTES];
    let mut has_prev = false;
    let mut frame = [0u8; FRAME_BYTES];
    let mut frame_idx = 0usize;

    loop {
        if cancel.load(Ordering::Acquire) {
            watchdog.finish();
            return Err(PhoenixError::Io(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "signature extraction cancelled",
            )));
        }
        if frame_idx >= MAX_VIDEO_FRAMES {
            break;
        }
        match read_exact_or_eof(&mut stdout, &mut frame) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => {
                watchdog.finish();
                return Err(PhoenixError::Io(e));
            }
        }
        if frame_idx.is_multiple_of(5) {
            dhash_2fps.push(frame_36x20_dhash(&frame));
        }
        let mean_luma =
            frame.iter().map(|&p| u32::from(p)).sum::<u32>() as f32 / FRAME_BYTES as f32;
        let is_fade = !(14.0..=245.0).contains(&mean_luma);
        if has_prev {
            let mad = frame
                .iter()
                .zip(prev.iter())
                .map(|(&a, &b)| u32::from(a.abs_diff(b)))
                .sum::<u32>() as f32
                / FRAME_BYTES as f32;
            let motion = ((mad.min(25.0) / 25.0) * 255.0).round() as u8;
            let mut cut: f32 = if mad > 28.0 {
                ((mad - 20.0) / 60.0).clamp(0.4, 1.0) * 200.0
            } else {
                0.0
            };
            if is_fade {
                cut = (cut * 1.5).clamp(160.0, 255.0);
            }
            motion_10fps.push(motion);
            cuts_10fps.push(cut.round() as u8);
        } else {
            motion_10fps.push(0);
            cuts_10fps.push(if is_fade { 160 } else { 0 });
        }
        prev.copy_from_slice(&frame);
        has_prev = true;
        frame_idx += 1;
    }
    let timed_out = watchdog.finish();
    if cancel.load(Ordering::Acquire) {
        return Err(PhoenixError::Io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "signature extraction cancelled",
        )));
    }
    if timed_out {
        return Err(PhoenixError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("ffmpeg video signature timed out on {}", path.display()),
        )));
    }

    let audio_20hz = if try_audio && !cancel.load(Ordering::Acquire) {
        match extract_audio_20hz(pipeline, path, audio_timeout, cancel) {
            Ok(a) => a,
            Err(e) if cancel.load(Ordering::Acquire) => return Err(e),
            Err(PhoenixError::Io(ref io_err)) if io_err.kind() == std::io::ErrorKind::TimedOut => {
                return Err(PhoenixError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    io_err.to_string(),
                )));
            }
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    if cancel.load(Ordering::Acquire) {
        return Err(PhoenixError::Io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "signature extraction cancelled",
        )));
    }

    // Boost cut seams where audio drops to near-silence right at a transition.
    if !audio_20hz.is_empty() {
        for (i, cut) in cuts_10fps.iter_mut().enumerate() {
            let a_idx = i * 2;
            if a_idx < audio_20hz.len() && audio_20hz[a_idx] <= 3 {
                *cut = (*cut).saturating_add(45);
            }
        }
    }

    let derived_dur_ms = (frame_idx as u64) * 100;
    Ok(VideoSignature {
        duration_ms: if duration_ms > 0 {
            duration_ms
        } else {
            derived_dur_ms
        },
        dhash_2fps,
        cuts_10fps,
        motion_10fps,
        audio_20hz,
    })
}

fn extract_audio_20hz(
    pipeline: &FfmpegVideoPipeline,
    path: &Path,
    timeout: Duration,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<u8>> {
    let mut cmd = pipeline.ffmpeg_command();
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(path)
        .arg("-vn")
        .arg("-sn")
        .arg("-dn")
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg("1000")
        .arg("-f")
        .arg("s16le")
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| FfmpegVideoPipeline::spawn_error_pub(pipeline.ffmpeg_program(), e))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| PhoenixError::Protocol("ffmpeg audio stdout pipe missing".into()))?;

    let watchdog = ChildWatchdog::spawn(child, timeout, Arc::clone(cancel));
    // 50 samples at 1000 Hz = 50 ms = 20 Hz, 2 bytes per i16 sample = 100 bytes.
    let mut buf = [0u8; 100];
    let mut out = Vec::new();
    loop {
        if cancel.load(Ordering::Acquire) || out.len() >= MAX_AUDIO_BUCKETS {
            break;
        }
        match read_exact_or_eof(&mut stdout, &mut buf) {
            Ok(true) => {
                let mut sum_sq = 0.0f64;
                for &pair in buf.as_chunks::<2>().0 {
                    let s = f64::from(i16::from_le_bytes(pair)) / 32768.0;
                    sum_sq += s * s;
                }
                let rms = (sum_sq / 50.0).sqrt();
                out.push((rms.clamp(0.0, 1.0) * 255.0).round() as u8);
            }
            Ok(false) | Err(_) => break,
        }
    }
    let timed_out = watchdog.finish();
    if cancel.load(Ordering::Acquire) {
        return Err(PhoenixError::Io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "audio signature extraction cancelled",
        )));
    }
    if timed_out {
        return Err(PhoenixError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("ffmpeg audio signature timed out on {}", path.display()),
        )));
    }
    Ok(out)
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Stage 2: Video↔Video Sub-Clip Containment (`V_single ⊂ V_comp`)
// ---------------------------------------------------------------------------

/// Verified visual (+ optional audio) containment of a single clip inside a compilation video.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubclipMatch {
    pub comp_start_ms: u64,
    pub comp_end_ms: u64,
    pub clip_in_ms: u64,
    pub clip_out_ms: u64,
    pub mean_hamming: f32,
    pub audio_corr: Option<f32>,
    pub confidence: f32,
}

/// Finds where `single` appears inside `comp` by sliding 3 anchor windows (20%, 50%, 80% of
/// `single`, up to 20 hashes = 10s each) across `comp.dhash_2fps`, expanding bidirectionally
/// to handle trimmed intros/outros, and refining offset with 20 Hz audio NCC when available.
pub fn find_subclip_in_compilation(
    single: &VideoSignature,
    comp: &VideoSignature,
) -> Option<SubclipMatch> {
    let s_hashes = &single.dhash_2fps;
    let c_hashes = &comp.dhash_2fps;
    if s_hashes.len() < 4 || c_hashes.len() < s_hashes.len().min(6) {
        return None;
    }

    let win_len = 20usize.min(s_hashes.len() / 2).max(4).min(s_hashes.len());
    if c_hashes.len() < win_len {
        return None;
    }

    let anchor_starts = [
        (s_hashes.len() * 20 / 100).min(s_hashes.len() - win_len),
        (s_hashes.len() * 50 / 100).min(s_hashes.len() - win_len),
        (s_hashes.len() * 80 / 100).min(s_hashes.len() - win_len),
    ];

    let mut best_hit: Option<(usize, usize, f32)> = None; // (s_anchor, c_pos, mean_hamming)
    for &s_start in &anchor_starts {
        let anchor = &s_hashes[s_start..s_start + win_len];
        for c_start in 0..=(c_hashes.len() - win_len) {
            let mut sum = 0u32;
            for k in 0..win_len {
                sum += (anchor[k] ^ c_hashes[c_start + k]).count_ones();
            }
            let mean = sum as f32 / win_len as f32;
            if mean <= 8.0 && best_hit.is_none_or(|(_, _, best_m)| mean < best_m) {
                best_hit = Some((s_start, c_start, mean));
            }
        }
    }

    let (s_anchor, c_anchor, _) = best_hit?;
    // Delta = c_idx - s_idx (can be negative if intro trimmed, so track signed offset).
    let mut s_lo = s_anchor;
    let mut c_lo = c_anchor;
    let mut bad_streak = 0usize;
    let mut last_good_lo = (s_lo, c_lo);
    while s_lo > 0 && c_lo > 0 {
        s_lo -= 1;
        c_lo -= 1;
        let d = (s_hashes[s_lo] ^ c_hashes[c_lo]).count_ones();
        if d <= 12 {
            bad_streak = 0;
            last_good_lo = (s_lo, c_lo);
        } else {
            bad_streak += 1;
            if bad_streak > 2 {
                break;
            }
        }
    }
    let (s_lo, c_lo) = last_good_lo;

    let mut s_hi = s_anchor + win_len;
    let mut c_hi = c_anchor + win_len;
    bad_streak = 0;
    let mut last_good_hi = (s_hi, c_hi);
    while s_hi < s_hashes.len() && c_hi < c_hashes.len() {
        let d = (s_hashes[s_hi] ^ c_hashes[c_hi]).count_ones();
        s_hi += 1;
        c_hi += 1;
        if d <= 12 {
            bad_streak = 0;
            last_good_hi = (s_hi, c_hi);
        } else {
            bad_streak += 1;
            if bad_streak > 2 {
                break;
            }
        }
    }
    let (s_hi, c_hi) = last_good_hi;

    let matched_frames = s_hi.saturating_sub(s_lo);
    // Require meaningful contiguous overlap (>= 4 frames = 2s, and >= 30% of single clip).
    if matched_frames < 4 || (matched_frames as f32 / s_hashes.len() as f32) < 0.30 {
        return None;
    }

    let mut total_hamming = 0u32;
    for k in 0..matched_frames {
        total_hamming += (s_hashes[s_lo + k] ^ c_hashes[c_lo + k]).count_ones();
    }
    let mean_hamming = total_hamming as f32 / matched_frames as f32;
    if mean_hamming > 8.5 {
        return None;
    }

    let clip_in_ms = (s_lo as u64) * 500;
    let raw_clip_out = (s_hi as u64) * 500;
    let clip_out_ms = if single.duration_ms > 0 {
        raw_clip_out.min(single.duration_ms)
    } else {
        raw_clip_out
    }
    .max(clip_in_ms);
    let mut comp_start_ms = (c_lo as u64) * 500;
    let raw_comp_end = (c_hi as u64) * 500;
    let mut comp_end_ms = if comp.duration_ms > 0 {
        raw_comp_end.min(comp.duration_ms)
    } else {
        raw_comp_end
    }
    .max(comp_start_ms);

    // Refine offset within ±1.0 s (±20 audio frames @ 20 Hz) via normalized cross-correlation.
    let mut audio_corr = None;
    if !single.audio_20hz.is_empty() && !comp.audio_20hz.is_empty() {
        let s_a0 = (clip_in_ms / 50) as usize;
        let s_a1 = ((clip_out_ms / 50) as usize).min(single.audio_20hz.len());
        let c_a0 = (comp_start_ms / 50) as usize;
        if s_a1 > s_a0 + 20 && c_a0 < comp.audio_20hz.len() {
            let a_len = s_a1 - s_a0;
            let mut best_r = -1.0f32;
            let mut best_lag: i32 = 0;
            for lag in -20i32..=20i32 {
                let c_off = c_a0 as isize + lag as isize;
                if c_off < 0 || (c_off as usize) + a_len > comp.audio_20hz.len() {
                    continue;
                }
                let r = ncc_u8(
                    &single.audio_20hz[s_a0..s_a0 + a_len],
                    &comp.audio_20hz[c_off as usize..c_off as usize + a_len],
                );
                if r > best_r {
                    best_r = r;
                    best_lag = lag;
                }
            }
            if best_r >= 0.55 {
                let shift_ms = i64::from(best_lag) * 50;
                comp_start_ms = (comp_start_ms as i64 + shift_ms).max(0) as u64;
                comp_end_ms =
                    (comp_end_ms as i64 + shift_ms).max(comp_start_ms as i64 + 500) as u64;
                if comp.duration_ms > 0 {
                    comp_end_ms = comp_end_ms.min(comp.duration_ms);
                }
                audio_corr = Some(best_r);
            }
        }
    }

    let visual_conf = (1.0 - (mean_hamming / 16.0)).clamp(0.0, 1.0);
    let audio_bonus = audio_corr.map_or(0.0, |r| (r - 0.55).max(0.0) * 0.2);
    let confidence = (visual_conf + audio_bonus).clamp(0.0, 1.0);

    Some(SubclipMatch {
        comp_start_ms,
        comp_end_ms,
        clip_in_ms,
        clip_out_ms,
        mean_hamming,
        audio_corr,
        confidence,
    })
}

// ---------------------------------------------------------------------------
// Stage 3: Direct Script↔Video Alignment (Cuts + Motion/Audio NCC)
// ---------------------------------------------------------------------------

/// Result of aligning a script's boundary + speed profile directly against a video signature.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DirectAlignResult {
    /// Offset in milliseconds (`video_t = script_t * rate + offset_ms`).
    pub offset_ms: i64,
    pub rate: f64,
    /// Best alignment score in `[0.0, 1.0]`.
    pub score: f32,
    /// Best non-overlapping (`|offset - best| > 5s`) runner-up score.
    pub second_score: f32,
    /// `score - second_score`.
    pub margin: f32,
}

/// Aligns a script (`speed_10hz` + weighted boundary timestamps `(ms, weight)`) against `video`.
pub fn align_script_to_video(
    speed_10hz: &[u8],
    boundaries: &[(u64, f32)],
    video: &VideoSignature,
) -> Option<DirectAlignResult> {
    align_script_to_video_range(speed_10hz, boundaries, video, false)
}

fn align_script_to_video_range(
    speed_10hz: &[u8],
    boundaries: &[(u64, f32)],
    video: &VideoSignature,
    allow_negative_start: bool,
) -> Option<DirectAlignResult> {
    if speed_10hz.len() < 10 || video.motion_10fps.len() < 10 {
        return None;
    }
    let smoothed_cuts = convolve_cuts_10fps(&video.cuts_10fps);
    let audio_onset_10hz = audio_onset_10hz(&video.audio_20hz);
    let s_len = speed_10hz.len();
    let v_len = video.motion_10fps.len();

    let min_start: isize = if allow_negative_start {
        -((s_len * 35 / 100) as isize)
    } else {
        0
    };
    let max_start: isize = v_len.saturating_sub(s_len / 2) as isize;
    let mut scores: Vec<(i64, f32)> = Vec::new();
    let total_boundary_w: f32 = boundaries.iter().map(|&(_, w)| w).sum::<f32>().max(1.0);

    // Evaluate offsets at 100 ms steps (1 frame at 10 fps).
    for start in min_start..=max_start {
        let s_off = (-start).max(0) as usize;
        let v_off = start.max(0) as usize;
        let s_rem = s_len.saturating_sub(s_off);
        let v_rem = v_len.saturating_sub(v_off);
        let overlap = s_rem.min(v_rem);
        let min_ratio = if allow_negative_start { 0.55 } else { 0.70 };
        if overlap < 10 || (overlap as f32 / s_len.min(v_len) as f32) < min_ratio {
            continue;
        }
        // 1. Cut-hit score on script boundaries that land inside the video timeline.
        let mut cut_sum = 0.0f32;
        let mut active_w = 0.0f32;
        for &(b_ms, w) in boundaries {
            let idx = start + (b_ms / 100) as isize;
            if idx >= 0 && (idx as usize) < smoothed_cuts.len() {
                cut_sum += w * smoothed_cuts[idx as usize];
                active_w += w;
            }
        }
        let denom_w = if allow_negative_start {
            active_w.max(1.0)
        } else {
            total_boundary_w
        };
        let cut_score = (cut_sum / denom_w).clamp(0.0, 1.0);

        // 2. Zero-mean NCC between script speed envelope and video motion (+ audio onset).
        let motion_r = ncc_u8(
            &speed_10hz[s_off..s_off + overlap],
            &video.motion_10fps[v_off..v_off + overlap],
        )
        .max(0.0);
        let audio_r = if audio_onset_10hz.len() >= v_off + overlap {
            ncc_u8(
                &speed_10hz[s_off..s_off + overlap],
                &audio_onset_10hz[v_off..v_off + overlap],
            )
            .max(0.0)
        } else {
            0.0
        };
        let combined = if audio_onset_10hz.len() >= v_off + overlap {
            0.45 * cut_score + 0.40 * motion_r + 0.15 * audio_r
        } else {
            0.50 * cut_score + 0.50 * motion_r
        };
        scores.push(((start as i64) * 100, combined));
    }

    let (best_off, best_score) = scores.iter().copied().max_by(|a, b| a.1.total_cmp(&b.1))?;
    let second_score = scores
        .iter()
        .filter(|&&(off, _)| (off - best_off).abs() > 5_000)
        .map(|&(_, s)| s)
        .fold(0.0f32, f32::max);

    Some(DirectAlignResult {
        offset_ms: best_off,
        rate: 1.0,
        score: best_score,
        second_score,
        margin: (best_score - second_score).max(0.0),
    })
}

/// Calibrates `(offset_ms, rate)` for a 1:1 matched video that may have a trimmed intro/outro
/// (positive or negative `offset_ms`) or PAL/NTSC speed drift (`0.65×..=1.35×`).
pub fn calibrate_1to1_drift(
    speed_10hz: &[u8],
    boundaries: &[(u64, f32)],
    video: &VideoSignature,
) -> Option<DirectAlignResult> {
    if speed_10hz.len() < 10 || video.motion_10fps.len() < 10 {
        return None;
    }
    let ratio = video.motion_10fps.len() as f64 / speed_10hz.len() as f64;
    let mut rates = vec![
        1.0,
        23.976 / 25.0,
        25.0 / 23.976,
        29.97 / 30.0,
        30.0 / 29.97,
    ];
    if (0.65..=1.35).contains(&ratio) {
        rates.push(ratio);
    }

    let mut best: Option<DirectAlignResult> = None;
    for rate in rates {
        let resampled = resample_u8(speed_10hz, rate);
        let scaled_bounds: Vec<(u64, f32)> = boundaries
            .iter()
            .map(|&(t, w)| (((t as f64) * rate).round() as u64, w))
            .collect();
        if let Some(mut res) = align_script_to_video_range(&resampled, &scaled_bounds, video, true)
        {
            res.rate = rate;
            if best.is_none_or(|b| res.score > b.score) {
                best = Some(res);
            }
        }
    }
    best
}

fn convolve_cuts_10fps(cuts: &[u8]) -> Vec<f32> {
    const KERNEL: [f32; 5] = [0.3, 0.7, 1.0, 0.7, 0.3];
    let n = cuts.len();
    let mut out = vec![0.0f32; n];
    for (i, slot) in out.iter_mut().enumerate() {
        let mut best = 0.0f32;
        for (k, &w) in KERNEL.iter().enumerate() {
            let idx = i as isize + (k as isize - 2);
            if idx >= 0 && (idx as usize) < n {
                let v = (f32::from(cuts[idx as usize]) / 255.0) * w;
                if v > best {
                    best = v;
                }
            }
        }
        *slot = best;
    }
    out
}

fn audio_onset_10hz(audio_20hz: &[u8]) -> Vec<u8> {
    if audio_20hz.len() < 4 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(audio_20hz.len() / 2);
    let mut prev = 0i16;
    for &pair in audio_20hz.as_chunks::<2>().0 {
        let cur = (i16::from(pair[0]) + i16::from(pair[1])) / 2;
        let diff = (cur - prev).unsigned_abs().min(255) as u8;
        out.push(diff);
        prev = cur;
    }
    out
}

fn resample_u8(src: &[u8], rate: f64) -> Vec<u8> {
    let out_len = ((src.len() as f64) * rate).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64 / rate).clamp(0.0, (src.len() - 1) as f64);
        let lo = pos.floor() as usize;
        let hi = (lo + 1).min(src.len() - 1);
        let frac = pos - lo as f64;
        let v = f64::from(src[lo]) * (1.0 - frac) + f64::from(src[hi]) * frac;
        out.push(v.round().clamp(0.0, 255.0) as u8);
    }
    out
}

/// Zero-mean normalized cross-correlation in `[-1.0, 1.0]`.
pub fn ncc_u8(a: &[u8], b: &[u8]) -> f32 {
    let n = a.len().min(b.len());
    if n < 2 {
        return 0.0;
    }
    let mean_a = a[..n].iter().map(|&x| f64::from(x)).sum::<f64>() / n as f64;
    let mean_b = b[..n].iter().map(|&x| f64::from(x)).sum::<f64>() / n as f64;
    let mut num = 0.0f64;
    let mut den_a = 0.0f64;
    let mut den_b = 0.0f64;
    for i in 0..n {
        let da = f64::from(a[i]) - mean_a;
        let db = f64::from(b[i]) - mean_b;
        num += da * db;
        den_a += da * da;
        den_b += db * db;
    }
    let denom = (den_a * den_b).sqrt();
    if denom < 1e-6 {
        0.0
    } else {
        (num / denom).clamp(-1.0, 1.0) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_and_unpack_dhashes_round_trip() {
        let orig = vec![0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210, 42];
        assert_eq!(unpack_dhashes(&pack_dhashes(&orig)), orig);
    }

    #[test]
    fn subclip_containment_finds_exact_span_with_trimmed_intro_and_audio_refinement() {
        let mut comp_hashes = Vec::new();
        for i in 0u64..120 {
            comp_hashes.push(i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        }
        // Single clip is 20s (40 hashes) matching comp frames 30..70 (15s..35s), with 2s extra intro.
        let mut single_hashes = vec![0xAAAA_AAAA_AAAA_AAAAu64; 4];
        single_hashes.extend_from_slice(&comp_hashes[30..70]);

        let single = VideoSignature {
            duration_ms: 22_000,
            dhash_2fps: single_hashes,
            cuts_10fps: vec![0; 220],
            motion_10fps: vec![0; 220],
            audio_20hz: Vec::new(),
        };
        let comp = VideoSignature {
            duration_ms: 60_000,
            dhash_2fps: comp_hashes,
            cuts_10fps: vec![0; 600],
            motion_10fps: vec![0; 600],
            audio_20hz: Vec::new(),
        };
        let m = find_subclip_in_compilation(&single, &comp).unwrap();
        assert_eq!(m.clip_in_ms, 2_000);
        assert_eq!(m.clip_out_ms, 22_000);
        assert_eq!(m.comp_start_ms, 15_000);
        assert_eq!(m.comp_end_ms, 35_000);
        assert!(m.confidence > 0.9);
    }

    #[test]
    fn direct_align_recovers_offset_from_cuts_and_motion_envelope() {
        // 100s compilation video (1000 frames @ 10 fps) with a distinctive motion/cut pattern at 30s..45s.
        let mut motion = vec![20u8; 1000];
        let mut cuts = vec![0u8; 1000];
        let mut script_speed = vec![0u8; 150];
        for i in 0..150 {
            let v = (((i as f32 * 0.35).sin() * 0.5 + 0.5) * 200.0) as u8;
            script_speed[i] = v;
            motion[300 + i] = v;
        }
        cuts[300] = 255;
        cuts[449] = 255;
        cuts[375] = 220;

        let video = VideoSignature {
            duration_ms: 100_000,
            dhash_2fps: vec![0; 200],
            cuts_10fps: cuts,
            motion_10fps: motion,
            audio_20hz: Vec::new(),
        };
        let bounds = [(0, 2.0), (7_500, 1.0), (14_900, 2.0)];
        let res = align_script_to_video(&script_speed, &bounds, &video).unwrap();
        assert!((res.offset_ms - 30_000).abs() <= 200, "got {res:?}");
        assert!(res.score > 0.85, "got {res:?}");
        assert!(res.margin > 0.3, "got {res:?}");
    }

    #[test]
    fn subclip_containment_clamps_end_to_video_durations() {
        let comp_hashes: Vec<u64> = (0u64..40)
            .map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15))
            .collect();
        let single = VideoSignature {
            duration_ms: 9_600, // slightly shorter than 20 * 500 = 10_000 ms
            dhash_2fps: comp_hashes[10..30].to_vec(),
            cuts_10fps: vec![0; 96],
            motion_10fps: vec![0; 96],
            audio_20hz: Vec::new(),
        };
        let comp = VideoSignature {
            duration_ms: 14_700, // slightly shorter than 30 * 500 = 15_000 ms
            dhash_2fps: comp_hashes,
            cuts_10fps: vec![0; 147],
            motion_10fps: vec![0; 147],
            audio_20hz: Vec::new(),
        };
        let m = find_subclip_in_compilation(&single, &comp).unwrap();
        assert_eq!(m.clip_out_ms, 9_600);
        assert_eq!(m.comp_end_ms, 14_700);
    }

    #[test]
    fn calibrate_1to1_detects_negative_offset_for_trimmed_intro() {
        // Script is 30s (300 frames @ 10 fps). Video trimmed the first 3.0s (30 frames) of intro,
        // so video[t] == script[t + 30] -> offset_ms == -3000 ms.
        let mut script_speed = vec![0u8; 300];
        for (i, slot) in script_speed.iter_mut().enumerate() {
            let v = (((i as f32 * 0.27).sin() * 0.5 + 0.5) * 180.0
                + ((i as f32 * 0.71).cos() * 0.5 + 0.5) * 60.0) as u8;
            *slot = v;
        }
        let motion = script_speed[30..].to_vec();
        let mut cuts = vec![0u8; motion.len()];
        cuts[120] = 255; // corresponds to script 15.0s -> video 12.0s
        let video = VideoSignature {
            duration_ms: 27_000,
            dhash_2fps: vec![0; 54],
            cuts_10fps: cuts,
            motion_10fps: motion,
            audio_20hz: Vec::new(),
        };
        let bounds = [(0, 2.0), (15_000, 1.5), (29_900, 2.0)];
        let res = calibrate_1to1_drift(&script_speed, &bounds, &video).unwrap();
        assert!((res.offset_ms - (-3_000)).abs() <= 200, "got {res:?}");
        assert!(res.score > 0.75, "got {res:?}");
    }

    #[cfg(unix)]
    #[test]
    fn hanging_ffmpeg_is_killed_promptly_on_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake_ffmpeg = dir.path().join("fake-ffmpeg.sh");
        std::fs::write(&fake_ffmpeg, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let pipeline = FfmpegVideoPipeline::with_programs(&fake_ffmpeg, &fake_ffmpeg);
        let cancel = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let err = extract_video_signature_with_timeouts(
            &pipeline,
            Path::new("dummy.mp4"),
            10_000,
            false,
            Duration::from_millis(200),
            Duration::from_millis(200),
            &cancel,
        )
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "hanging ffmpeg should be killed promptly, took {:?}",
            started.elapsed()
        );
        assert!(matches!(err, PhoenixError::Io(ref e) if e.kind() == std::io::ErrorKind::TimedOut));
    }

    #[cfg(unix)]
    #[test]
    fn partial_frame_then_hang_returns_timed_out_and_never_runs_audio() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake_ffmpeg = dir.path().join("fake-partial-ffmpeg.sh");
        let audio_marker = dir.path().join("audio-invoked");
        // Emit 1 full 36x20=720-byte frame on video pass then hang; touch marker if audio pass runs.
        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = \"-vn\" ]; then\n    touch \"{}\"\n    exit 0\n  fi\ndone\ndd if=/dev/zero bs=720 count=1 2>/dev/null\nsleep 30\n",
            audio_marker.display()
        );
        std::fs::write(&fake_ffmpeg, script).unwrap();
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let pipeline = FfmpegVideoPipeline::with_programs(&fake_ffmpeg, &fake_ffmpeg);
        let cancel = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let err = extract_video_signature_with_timeouts(
            &pipeline,
            Path::new("dummy.mp4"),
            10_000,
            true,
            Duration::from_millis(250),
            Duration::from_millis(250),
            &cancel,
        )
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "partial-frame hang should time out promptly, took {:?}",
            started.elapsed()
        );
        assert!(
            matches!(err, PhoenixError::Io(ref e) if e.kind() == std::io::ErrorKind::TimedOut),
            "expected TimedOut on partial hang, got {err:?}"
        );
        assert!(
            !audio_marker.exists(),
            "audio pass must not run after video pass timed out"
        );
    }
}
