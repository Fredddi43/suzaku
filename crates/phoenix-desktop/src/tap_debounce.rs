//! Give a single image click a short head start on the OS double-click interval.
//! Rune supplies the click count, including the platform's time and distance limits.
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const TAP_WINDOW: Duration = Duration::from_millis(135);

pub fn mono_s() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TapDebounce {
    pending: Option<f64>,
    fired: bool,
    paired: bool,
}

impl TapDebounce {
    /// On a second down, zoom and cancel the first click. A slower pair can
    /// arrive after the toggle was shown, in which case restore the previous UI.
    pub fn down(&mut self, clicks: u32) -> Option<bool> {
        self.paired = clicks.is_multiple_of(2) && (self.pending.is_some() || self.fired);
        let restore = self.paired.then_some(self.fired);
        self.pending = None;
        self.fired = false;
        restore
    }

    /// Rune also fires a press on release of the second click. Ignore that release.
    pub fn press(&mut self, now: f64) -> bool {
        if self.paired {
            return false;
        }
        self.pending = Some(now);
        true
    }

    pub fn take_due(&mut self, now: f64) -> bool {
        if self
            .pending
            .is_some_and(|at| now - at >= TAP_WINDOW.as_secs_f64())
        {
            self.pending = None;
            self.fired = true;
            return true;
        }
        false
    }

    pub fn is_waiting(&self) -> bool {
        self.pending.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_click_is_visible_within_150_ms() {
        let mut t = TapDebounce::default();
        assert_eq!(t.down(1), None);
        assert!(t.press(1.0));
        assert!(!t.take_due(1.1));
        assert!(t.take_due(1.15));
        assert!(!t.take_due(2.0));
    }

    #[test]
    fn zoom_uses_the_second_down_and_ignores_its_release() {
        let mut t = TapDebounce::default();
        for (click, slow) in [(1, false), (3, true)] {
            assert_eq!(t.down(click), None);
            t.press(1.0);
            if slow {
                assert!(t.take_due(1.16));
            }
            assert_eq!(t.down(click + 1), Some(slow));
            assert!(!t.press(1.3));
            assert!(!t.take_due(2.0));
        }
    }

    #[test]
    fn a_new_click_run_never_undoes_an_earlier_single() {
        let mut t = TapDebounce::default();
        t.down(1);
        t.press(1.0);
        assert!(t.take_due(1.2));
        t.down(1);
        t.press(1.3);
        assert_eq!(t.down(2), Some(false));
        assert_eq!(TapDebounce::default().down(2), None);
    }
}
