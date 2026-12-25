//! Test-only helper for "this stays fast" guards that must not flake when the whole suite runs
//! on a loaded machine.
//!
//! A bare `elapsed() < 500 ms` measures the scheduler as much as the code: with dozens of tests
//! sharing a few cores, one preemption makes a 15 ms operation look like 500 ms. A guard here
//! passes when **either**
//!
//! * the operation beat the absolute bound (the normal case on a calm machine), **or**
//! * it stayed within `rel_limit` times a *reference* workload timed right next to it, in the
//!   same attempt. The reference is the plain linear pass the operation has to do anyway, so
//!   load slows both about equally while an algorithmic regression (quadratic scan, per-item
//!   query) blows the ratio up by orders of magnitude.
//!
//! The pair is retried a few times; a guard fails only when every attempt was slower than both
//! limits.

use std::hint::black_box;
use std::time::{Duration, Instant};

/// How one attempt compared.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub op: Duration,
    pub reference: Duration,
}

impl Sample {
    pub fn ratio(&self) -> f64 {
        self.op.as_secs_f64() / self.reference.as_secs_f64().max(1e-6)
    }
}

/// Times `reference` then `op` back to back, up to `attempts` times, stopping at the first
/// attempt that satisfies the guard. Panics with every sample when none did. Returns the
/// accepted sample (so a test can print it while tuning limits).
#[track_caller]
pub fn assert_fast(
    label: &str,
    abs_bound: Duration,
    rel_limit: f64,
    attempts: usize,
    mut reference: impl FnMut(),
    mut op: impl FnMut(),
) -> Sample {
    let mut samples = Vec::new();
    for _ in 0..attempts.max(1) {
        let started = Instant::now();
        reference();
        let reference_took = started.elapsed();
        let started = Instant::now();
        op();
        let op_took = started.elapsed();
        let sample = Sample {
            op: op_took,
            reference: reference_took,
        };
        if op_took < abs_bound || sample.ratio() <= rel_limit {
            return sample;
        }
        samples.push(sample);
    }
    let seen: Vec<String> = samples
        .iter()
        .map(|s| {
            format!(
                "op {:?} vs reference {:?} (x{:.1})",
                s.op,
                s.reference,
                s.ratio()
            )
        })
        .collect();
    panic!(
        "{label}: slower than {abs_bound:?} and than {rel_limit}x its reference in all {} attempts: {}",
        samples.len(),
        seen.join("; ")
    );
}

/// `black_box` for reference workloads, so the optimiser cannot delete them.
pub fn keep<T>(value: T) -> T {
    black_box(value)
}
