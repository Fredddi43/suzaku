//! Turns a script and the player's clock into device commands, with no I/O and no real clock:
//! every method takes `now_ms` (a monotonic millisecond count), so tests drive it with a fake
//! clock.
//!
//! The player pushes [`Sample`]s (video position, rate, playing). [`Clock`] extrapolates between
//! samples and notices jumps (a seek, a loop, an A–B wrap). [`Scheduler::tick`] then emits the
//! next stroke or intensity when the previous action has been reached, and a [`Out::Stop`] the
//! moment playback pauses, the samples stop arriving (a frozen UI) or the script ends.

use std::sync::Arc;

use phoenix_media::funscript::{Funscript, HEAT_FULL_SPEED};

/// A difference between the extrapolated and the reported position above this is a seek.
pub const SEEK_TOLERANCE_MS: f64 = 250.0;
/// Without a fresh sample for this long the device is stopped (the UI froze or the viewer died).
pub const WATCHDOG_MS: u64 = 1_500;
/// Shortest stroke duration sent to a device.
pub const MIN_MOVE_MS: u32 = 30;
/// Longest stroke duration sent (a very sparse script holds the position instead).
pub const MAX_MOVE_MS: u32 = 30_000;

/// What the player reports.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub video_ms: i64,
    pub rate: f32,
    pub playing: bool,
}

/// Extrapolates the video position between samples.
#[derive(Debug, Clone, Copy, Default)]
pub struct Clock {
    base_video_ms: f64,
    base_at: u64,
    rate: f64,
    playing: bool,
    last_sample_at: u64,
    seen: bool,
}

impl Clock {
    /// Takes a new sample; `true` when it is a discontinuity (first sample, a seek, or playback
    /// that resumed at a different place than the clock had run to).
    pub fn set(&mut self, now_ms: u64, s: Sample) -> bool {
        let predicted = self.video_ms(now_ms);
        let jumped = !self.seen || (predicted - s.video_ms as f64).abs() > SEEK_TOLERANCE_MS;
        self.seen = true;
        self.base_video_ms = s.video_ms as f64;
        self.base_at = now_ms;
        self.rate = f64::from(s.rate.max(0.0));
        self.playing = s.playing;
        self.last_sample_at = now_ms;
        jumped
    }

    /// Video position at `now_ms`.
    pub fn video_ms(&self, now_ms: u64) -> f64 {
        if self.playing {
            self.base_video_ms + now_ms.saturating_sub(self.base_at) as f64 * self.rate
        } else {
            self.base_video_ms
        }
    }

    pub fn playing(&self) -> bool {
        self.playing
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Milliseconds since the last sample arrived.
    pub fn since_sample(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.last_sample_at)
    }
}

/// How the device is driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A linear device: positions over a duration.
    Linear,
    /// A vibrator or other scalar actuator: an intensity from the stroke speed.
    Scalar,
}

/// What to tell the device.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Out {
    /// Move to `pos` (0–1) taking `duration_ms`.
    Move { pos: f32, duration_ms: u32 },
    /// Set an intensity 0–1.
    Level(f32),
    /// Stop moving.
    Stop,
}

pub struct Scheduler {
    script: Arc<Funscript>,
    mode: Mode,
    offset_ms: i64,
    latency_ms: i64,
    min_gap_ms: u64,
    clock: Clock,
    /// Index of the next action not yet commanded.
    cursor: usize,
    needs_seek: bool,
    running: bool,
    last_send_at: Option<u64>,
    /// The watchdog fired: ignore ticks until a fresh sample arrives.
    stalled: bool,
}

impl Scheduler {
    /// `script` must already be baked for inversion (`Funscript::baked`).
    pub fn new(
        script: Arc<Funscript>,
        mode: Mode,
        offset_ms: i64,
        latency_ms: i64,
        min_gap_ms: u64,
    ) -> Self {
        Self {
            script,
            mode,
            offset_ms,
            latency_ms,
            min_gap_ms,
            clock: Clock::default(),
            cursor: 0,
            needs_seek: true,
            running: false,
            last_send_at: None,
            stalled: false,
        }
    }

    pub fn set_offset(&mut self, offset_ms: i64) {
        if offset_ms != self.offset_ms {
            self.offset_ms = offset_ms;
            self.needs_seek = true;
        }
    }

    pub fn set_latency(&mut self, latency_ms: i64) {
        self.latency_ms = latency_ms;
    }

    #[cfg(test)]
    pub fn running(&self) -> bool {
        self.running
    }

    /// Takes the player's latest state.
    pub fn sample(&mut self, now_ms: u64, s: Sample) {
        self.stalled = false;
        if self.clock.set(now_ms, s) {
            self.needs_seek = true;
        }
    }

    /// Stops now (viewer closed, device removed, plugin turned off). Returns a stop if the
    /// device was being driven.
    pub fn stop(&mut self) -> Option<Out> {
        self.needs_seek = true;
        if self.running {
            self.running = false;
            self.last_send_at = None;
            Some(Out::Stop)
        } else {
            None
        }
    }

    fn script_time(&self, now_ms: u64) -> f64 {
        self.clock.video_ms(now_ms)
            + self.offset_ms as f64
            + self.latency_ms as f64 * self.clock.rate()
    }

    /// Commands due at `now_ms`: at most one stroke or level, or a stop.
    pub fn tick(&mut self, now_ms: u64) -> Option<Out> {
        if self.stalled {
            return None;
        }
        if self.running && self.clock.since_sample(now_ms) > WATCHDOG_MS {
            self.stalled = true;
            return self.stop();
        }
        if !self.clock.playing() || self.clock.rate() <= 0.0 {
            return self.stop();
        }
        let t = self.script_time(now_ms);
        let actions = &self.script.actions;
        let n = actions.len();
        if self.needs_seek {
            self.cursor = self.script.next_index(t.floor() as i64);
            self.needs_seek = false;
        }
        if self.cursor >= n {
            // Past the last action: the device rests where the script ended.
            return if t > actions.last().map_or(0.0, |a| a.at as f64) + 500.0 {
                self.stop()
            } else {
                None
            };
        }
        if self
            .last_send_at
            .is_some_and(|at| now_ms.saturating_sub(at) < self.min_gap_ms)
        {
            return None;
        }
        // The newest action whose previous action has been reached.
        let mut due = None;
        let mut next = self.cursor;
        while next < n && (next == 0 || t >= actions[next - 1].at as f64) {
            due = Some(next);
            next += 1;
        }
        let k = due?;
        self.cursor = next;
        let target = actions[k];
        let out = match self.mode {
            Mode::Linear => {
                let script_ms = (target.at as f64 - t).max(0.0);
                let real_ms = (script_ms / self.clock.rate()).round();
                Out::Move {
                    pos: target.pos / 100.0,
                    duration_ms: (real_ms as u32).clamp(MIN_MOVE_MS, MAX_MOVE_MS),
                }
            }
            Mode::Scalar => {
                let level = if k == 0 {
                    0.0
                } else {
                    let prev = actions[k - 1];
                    let span = (target.at - prev.at).max(1) as f32 / 1000.0;
                    ((target.pos - prev.pos).abs() / span / HEAT_FULL_SPEED).clamp(0.0, 1.0)
                };
                Out::Level(level)
            }
        };
        self.running = true;
        self.last_send_at = Some(now_ms);
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_media::funscript::parse;

    fn script() -> Arc<Funscript> {
        // 0 at 0 ms, 100 at 1000, 0 at 2000, 50 at 3000.
        Arc::new(
            parse(br#"{"actions":[{"at":0,"pos":0},{"at":1000,"pos":100},{"at":2000,"pos":0},{"at":3000,"pos":50}]}"#)
                .unwrap(),
        )
    }

    fn playing(video_ms: i64) -> Sample {
        Sample {
            video_ms,
            rate: 1.0,
            playing: true,
        }
    }

    fn sched() -> Scheduler {
        Scheduler::new(script(), Mode::Linear, 0, 0, 0)
    }

    #[test]
    fn strokes_are_sent_as_each_previous_action_is_reached() {
        let mut s = sched();
        s.sample(0, playing(0));
        // At the first action the device is sent towards the second one, a second away.
        assert_eq!(
            s.tick(0),
            Some(Out::Move {
                pos: 1.0,
                duration_ms: 1_000
            })
        );
        assert_eq!(
            s.tick(10),
            None,
            "nothing is due until the next action's predecessor"
        );
        s.sample(1_000, playing(1_000));
        assert_eq!(
            s.tick(1_000),
            Some(Out::Move {
                pos: 0.0,
                duration_ms: 1_000
            })
        );
        s.sample(2_000, playing(2_000));
        assert_eq!(
            s.tick(2_000),
            Some(Out::Move {
                pos: 0.5,
                duration_ms: 1_000
            })
        );
        // Past the end the device rests, then is told to stop.
        s.sample(3_200, playing(3_200));
        assert_eq!(s.tick(3_200), None);
        s.sample(4_200, playing(4_200));
        assert_eq!(s.tick(4_200), Some(Out::Stop));
    }

    #[test]
    fn pausing_stops_the_device_once() {
        let mut s = sched();
        s.sample(0, playing(0));
        s.tick(0);
        s.sample(
            500,
            Sample {
                video_ms: 500,
                rate: 1.0,
                playing: false,
            },
        );
        assert_eq!(s.tick(500), Some(Out::Stop));
        assert_eq!(s.tick(510), None, "already stopped");
        assert!(!s.running());
    }

    #[test]
    fn a_seek_restarts_from_the_new_position() {
        let mut s = sched();
        s.sample(0, playing(0));
        s.tick(0);
        // The player jumps to 1500 ms while the clock expected ~100 ms.
        s.sample(100, playing(1_500));
        assert_eq!(
            s.tick(100),
            Some(Out::Move {
                pos: 0.0,
                duration_ms: 500
            }),
            "heads for the next action, 500 ms away"
        );
        // Jumping back replays earlier strokes.
        s.sample(200, playing(100));
        assert_eq!(
            s.tick(200),
            Some(Out::Move {
                pos: 1.0,
                duration_ms: 900
            })
        );
    }

    #[test]
    fn rate_scales_durations_and_the_clock() {
        let mut s = sched();
        s.sample(
            0,
            Sample {
                video_ms: 0,
                rate: 2.0,
                playing: true,
            },
        );
        assert_eq!(
            s.tick(0),
            Some(Out::Move {
                pos: 1.0,
                duration_ms: 500
            }),
            "a second of script in half a second"
        );
        // Two script seconds pass in one real second at 2x.
        s.sample(
            500,
            Sample {
                video_ms: 1_000,
                rate: 2.0,
                playing: true,
            },
        );
        assert_eq!(
            s.tick(500),
            Some(Out::Move {
                pos: 0.0,
                duration_ms: 500
            })
        );
    }

    #[test]
    fn offset_shifts_and_latency_advances_the_script() {
        // A negative offset makes the device act later; a positive one earlier.
        let mut delayed = Scheduler::new(script(), Mode::Linear, -500, 0, 0);
        delayed.sample(0, playing(1_000));
        // Script time is 500 ms: the next action is at 1000, 500 ms away.
        assert_eq!(
            delayed.tick(0),
            Some(Out::Move {
                pos: 1.0,
                duration_ms: 500
            })
        );
        let mut early = Scheduler::new(script(), Mode::Linear, 0, 200, 0);
        early.sample(0, playing(1_000));
        // Latency 200 ms shifts script time to 1200: the next action is 800 ms away.
        assert_eq!(
            early.tick(0),
            Some(Out::Move {
                pos: 0.0,
                duration_ms: 800
            })
        );
    }

    #[test]
    fn a_frozen_ui_trips_the_watchdog() {
        let mut s = sched();
        s.sample(0, playing(0));
        s.tick(0);
        assert_ne!(
            s.tick(WATCHDOG_MS),
            Some(Out::Stop),
            "exactly at the limit is still fine"
        );
        assert_eq!(s.tick(WATCHDOG_MS + 1), Some(Out::Stop));
        assert_eq!(
            s.tick(WATCHDOG_MS + 50),
            None,
            "stays stopped until a fresh sample"
        );
        s.sample(WATCHDOG_MS + 100, playing(1_700));
        assert!(
            s.tick(WATCHDOG_MS + 100).is_some(),
            "a fresh sample resumes"
        );
    }

    #[test]
    fn dense_scripts_are_throttled_to_the_device_gap() {
        let dense = Arc::new(
            parse(br#"{"actions":[{"at":0,"pos":0},{"at":20,"pos":100},{"at":40,"pos":0},{"at":60,"pos":100},{"at":80,"pos":0},{"at":1000,"pos":50}]}"#)
                .unwrap(),
        );
        let mut s = Scheduler::new(dense, Mode::Linear, 0, 0, 100);
        s.sample(0, playing(0));
        assert!(s.tick(0).is_some());
        s.sample(50, playing(50));
        assert_eq!(s.tick(50), None, "inside the 100 ms gap");
        s.sample(100, playing(100));
        // By 100 ms every dense action is behind us: the newest due one is sent, not each of them.
        let out = s.tick(100).expect("one command");
        assert_eq!(
            out,
            Out::Move {
                pos: 0.5,
                duration_ms: 900
            }
        );
    }

    #[test]
    fn scalar_mode_maps_stroke_speed_to_intensity() {
        let mut s = Scheduler::new(script(), Mode::Scalar, 0, 0, 0);
        s.sample(0, playing(0));
        // 0 -> 100 over one second = 100 units/s of a 400 units/s full scale.
        let Some(Out::Level(level)) = s.tick(0) else {
            panic!()
        };
        assert!((level - 0.25).abs() < 0.001, "{level}");
        s.sample(2_000, playing(2_000));
        // The last stroke, 0 -> 50 over a second, is gentler.
        let Some(Out::Level(level)) = s.tick(2_000) else {
            panic!()
        };
        assert!((level - 0.125).abs() < 0.001, "{level}");
    }

    #[test]
    fn stop_reports_only_when_something_ran() {
        let mut s = sched();
        assert_eq!(s.stop(), None);
        s.sample(0, playing(0));
        s.tick(0);
        assert_eq!(s.stop(), Some(Out::Stop));
        assert_eq!(s.stop(), None);
    }

    #[test]
    fn the_clock_extrapolates_while_playing_and_holds_while_paused() {
        let mut c = Clock::default();
        assert!(
            c.set(0, playing(1_000)),
            "the first sample is a discontinuity"
        );
        assert_eq!(c.video_ms(400), 1_400.0);
        assert!(!c.set(400, playing(1_410)), "within tolerance");
        assert!(c.set(500, playing(9_000)));
        c.set(
            600,
            Sample {
                video_ms: 9_100,
                rate: 1.0,
                playing: false,
            },
        );
        assert_eq!(c.video_ms(5_000), 9_100.0);
    }
}
