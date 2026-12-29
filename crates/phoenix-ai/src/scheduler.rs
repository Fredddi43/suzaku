//! Idle/batched AI backfill scheduler (D10): a priority queue with
//! preemption (`ViewportNow` > `CurrentFolder` > `BackgroundIdle`), dedup and
//! priority promotion by `(item_id, model_id)`, a retry cap with a dead
//! letter, progress statistics, and resumable checkpoints.

use std::collections::HashMap;

use phoenix_core::{ItemId, PhoenixError, Result};
use serde::{Deserialize, Serialize};

/// Priority tiers for backfill work, from most to least urgent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackfillPriority {
    /// Item currently visible in the viewport. Highest priority.
    ViewportNow,
    /// Item inside the folder the user is browsing.
    CurrentFolder,
    /// Everything else; runs only as a background job.
    BackgroundIdle,
}

impl BackfillPriority {
    /// Numeric urgency used for ordering: higher rank wins.
    pub fn rank(self) -> u8 {
        match self {
            BackfillPriority::ViewportNow => 3,
            BackfillPriority::CurrentFolder => 2,
            BackfillPriority::BackgroundIdle => 1,
        }
    }
}

/// A single unit of backfill work, tracked by its `(item_id, model_id)` key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillJob {
    pub item_id: ItemId,
    pub priority: BackfillPriority,
    pub model_id: String,
}

/// Runtime configuration for the backfill scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerConfig {
    /// Upper bound on jobs in flight at once: `claim_batch` never exceeds
    /// `max_concurrency - in_flight` regardless of the requested `limit`.
    pub max_concurrency: usize,
    /// How many times a failed job is re-queued before it is dead-lettered
    /// (total runs are `max_retries + 1`; `0` dead-letters on first failure).
    pub max_retries: u32,
    /// Only run while `claim_batch` is told the host is idle.
    pub idle_only: bool,
    /// Master switch: while `true`, `claim_batch` returns nothing.
    pub paused: bool,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 4,
            max_retries: 3,
            idle_only: false,
            paused: false,
        }
    }
}

/// Progress counters reported by [`BackfillQueue::progress_snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BackfillStats {
    /// Jobs still queued and not yet claimed.
    pub pending: usize,
    /// Jobs claimed and awaiting `mark_succeeded` / `mark_failed`.
    pub in_flight: usize,
    /// Jobs that completed successfully.
    pub completed: u64,
    /// Jobs permanently failed after exhausting `max_retries` (dead-lettered).
    pub failed: u64,
}

/// A pending job with its FIFO sequence number: within one priority tier,
/// lower sequence numbers are claimed first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct QueuedJob {
    job: BackfillJob,
    seq: u64,
}

type JobKey = String;
/// Composite key for a job's retry budget: `item_id:model_id`.
fn job_key(item_id: ItemId, model_id: &str) -> String {
    format!("{}:{model_id}", item_id.0)
}

/// Priority backfill queue with dedup, promotion, retry cap, and checkpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackfillQueue {
    config: SchedulerConfig,
    pending: Vec<QueuedJob>,
    in_flight: Vec<BackfillJob>,
    /// Failures so far for every job that is pending or in flight.
    attempts: HashMap<JobKey, u32>,
    /// Jobs that exhausted `max_retries` and will not be re-run.
    dead_letter: Vec<BackfillJob>,
    completed: u64,
    failed: u64,
    next_seq: u64,
}

impl Default for BackfillQueue {
    fn default() -> Self {
        Self::new(SchedulerConfig::default())
    }
}

impl BackfillQueue {
    pub fn new(config: SchedulerConfig) -> Self {
        Self {
            config,
            pending: Vec::new(),
            in_flight: Vec::new(),
            attempts: HashMap::new(),
            dead_letter: Vec::new(),
            completed: 0,
            failed: 0,
            next_seq: 0,
        }
    }

    pub fn config(&self) -> &SchedulerConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut SchedulerConfig {
        &mut self.config
    }

    pub fn pause(&mut self) {
        self.config.paused = true;
    }

    pub fn resume(&mut self) {
        self.config.paused = false;
    }

    /// Enqueue `job`.
    ///
    /// Jobs are deduplicated by `(item_id, model_id)`:
    /// * a job already in flight is ignored (its current run covers it);
    /// * a duplicate of a pending job is ignored unless its priority is
    ///   higher, in which case the pending job is promoted — e.g. a
    ///   `BackgroundIdle` job scrolled into view becomes `ViewportNow` —
    ///   and moves to the back of its (new) tier, keeping a single entry.
    pub fn push(&mut self, job: BackfillJob) {
        if self
            .in_flight
            .iter()
            .any(|j| j.item_id == job.item_id && j.model_id == job.model_id)
        {
            return;
        }
        if let Some(existing) = self
            .pending
            .iter_mut()
            .find(|q| q.job.item_id == job.item_id && q.job.model_id == job.model_id)
        {
            if job.priority.rank() > existing.job.priority.rank() {
                existing.job.priority = job.priority;
                existing.seq = self.next_seq;
                self.next_seq += 1;
            }
            return;
        }
        self.pending.push(QueuedJob {
            job,
            seq: self.next_seq,
        });
        self.next_seq += 1;
    }

    /// Claim up to `limit` jobs, in priority order with FIFO inside a tier.
    ///
    /// Gating rules, applied in order:
    /// * `config.paused` — nothing is ever claimed.
    /// * `config.idle_only` and a busy host (`host_is_idle == false`) —
    ///   nothing is claimed, including `ViewportNow`; backfill only runs
    ///   during an idle window ("only idle runs").
    /// * otherwise all three tiers are eligible, so a `ViewportNow` job
    ///   preempts `CurrentFolder` / `BackgroundIdle` work, and a viewport
    ///   job still runs during an idle window ("`ViewportNow` can still
    ///   run").
    ///
    /// The batch is additionally capped by the remaining `max_concurrency`
    /// capacity (slots currently in flight are not over-subscribed).
    pub fn claim_batch(&mut self, limit: usize, host_is_idle: bool) -> Vec<BackfillJob> {
        if self.config.paused || (self.config.idle_only && !host_is_idle) {
            return Vec::new();
        }
        let capacity = limit.min(
            self.config
                .max_concurrency
                .saturating_sub(self.in_flight.len()),
        );
        if capacity == 0 {
            return Vec::new();
        }
        self.pending.sort_by(|a, b| {
            b.job
                .priority
                .rank()
                .cmp(&a.job.priority.rank())
                .then(a.seq.cmp(&b.seq))
        });
        let take = capacity.min(self.pending.len());
        let claimed: Vec<BackfillJob> = self
            .pending
            .drain(..take)
            .map(|queued| queued.job)
            .collect();
        for job in &claimed {
            self.in_flight.push(job.clone());
            self.attempts
                .entry(job_key(job.item_id, &job.model_id))
                .or_insert(0);
        }
        claimed
    }

    /// Record `job` as completed successfully.
    pub fn mark_succeeded(&mut self, job: &BackfillJob) {
        if !self.remove_in_flight(job) {
            return;
        }
        self.attempts.remove(&job_key(job.item_id, &job.model_id));
        self.completed += 1;
    }

    /// Releases an in-flight `job` without changing `completed` or `failed` counters (used when
    /// a library re-index invalidates results that were extracted before the clear).
    pub fn discard_in_flight(&mut self, job: &BackfillJob) {
        if !self.remove_in_flight(job) {
            return;
        }
        self.attempts.remove(&job_key(job.item_id, &job.model_id));
    }

    /// Record `job` as failed: it is re-queued at the back of its tier until
    /// it has failed `max_retries` times, then moved to the dead letter.
    pub fn mark_failed(&mut self, job: &BackfillJob) {
        if !self.remove_in_flight(job) {
            return;
        }
        let key = job_key(job.item_id, &job.model_id);
        let attempts = self.attempts.remove(&key).unwrap_or(0) + 1;
        if attempts > self.config.max_retries {
            self.dead_letter.push(job.clone());
            self.failed += 1;
        } else {
            self.attempts.insert(key, attempts);
            self.pending.push(QueuedJob {
                job: job.clone(),
                seq: self.next_seq,
            });
            self.next_seq += 1;
        }
    }

    /// Current queue counters.
    pub fn progress_snapshot(&self) -> BackfillStats {
        BackfillStats {
            pending: self.pending.len(),
            in_flight: self.in_flight.len(),
            completed: self.completed,
            failed: self.failed,
        }
    }

    /// Jobs permanently failed after exhausting `max_retries`.
    pub fn dead_letter(&self) -> &[BackfillJob] {
        &self.dead_letter
    }

    /// Re-queues all dead-lettered jobs with fresh retry budgets and resets the failed counter.
    /// Returns the number of dead-lettered jobs moved back to pending.
    pub fn retry_dead_letter(&mut self) -> usize {
        let jobs = std::mem::take(&mut self.dead_letter);
        self.failed = 0;
        let mut requeued = 0usize;
        for job in jobs {
            let key = job_key(job.item_id, &job.model_id);
            let already_active = self
                .in_flight
                .iter()
                .any(|j| j.item_id == job.item_id && j.model_id == job.model_id);
            if !already_active {
                self.attempts.remove(&key);
                let before = self.pending.len();
                self.push(job);
                if self.pending.len() > before {
                    requeued += 1;
                }
            }
        }
        requeued
    }

    /// Clears pending and dead-lettered jobs and resets completed/failed counters for a full
    /// library re-index. Any currently in-flight jobs remain tracked so their workers release
    /// cleanly without leaking slots.
    pub fn reset_for_reindex(&mut self) {
        self.pending.clear();
        self.dead_letter.clear();
        self.completed = 0;
        self.failed = 0;
        let active_keys: std::collections::HashSet<JobKey> = self
            .in_flight
            .iter()
            .map(|j| job_key(j.item_id, &j.model_id))
            .collect();
        self.attempts.retain(|k, _| active_keys.contains(k));
    }

    /// Jobs still waiting to be claimed.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Serialize the full queue state (including pending, in-flight,
    /// attempts, dead letter, and config) so it can be resumed later.
    pub fn checkpoint(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self)
            .map_err(|e| PhoenixError::Storage(format!("scheduler checkpoint: {e}")))
    }

    /// Resume a queue from a [`Self::checkpoint`] payload.
    ///
    /// This is crash recovery: jobs that were claimed at checkpoint time had
    /// their worker process die, so `restore` re-queues them (at the back of
    /// their tier) instead of stranding them in flight. Each restored crash
    /// counts as one failed attempt against `max_retries`; a job that has
    /// exhausted the cap is dead-lettered instead of re-queued, so a
    /// crash-looping job cannot bypass the retry cap. The completed /
    /// dead-letter counters are preserved.
    pub fn restore(bytes: &[u8]) -> Result<Self> {
        let mut queue: Self = serde_json::from_slice(bytes)
            .map_err(|e| PhoenixError::Storage(format!("scheduler restore: {e}")))?;
        let interrupted = std::mem::take(&mut queue.in_flight);
        for job in interrupted {
            let key = job_key(job.item_id, &job.model_id);
            let attempts = queue.attempts.remove(&key).unwrap_or(0) + 1;
            if attempts > queue.config.max_retries {
                queue.dead_letter.push(job);
                queue.failed += 1;
                continue;
            }
            queue.attempts.insert(key, attempts);
            queue.pending.push(QueuedJob {
                job,
                seq: queue.next_seq,
            });
            queue.next_seq += 1;
        }
        Ok(queue)
    }

    /// Drop `job` from the in-flight set; returns whether it was present.
    fn remove_in_flight(&mut self, job: &BackfillJob) -> bool {
        let before = self.in_flight.len();
        self.in_flight
            .retain(|j| j.item_id != job.item_id || j.model_id != job.model_id);
        self.in_flight.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::BackfillPriority::{BackgroundIdle, CurrentFolder, ViewportNow};
    use super::*;

    fn job(item: u32, priority: BackfillPriority, model: &str) -> BackfillJob {
        BackfillJob {
            item_id: ItemId(item),
            priority,
            model_id: model.to_string(),
        }
    }

    fn ids(jobs: &[BackfillJob]) -> Vec<u32> {
        jobs.iter().map(|j| j.item_id.0).collect()
    }

    fn config() -> SchedulerConfig {
        SchedulerConfig {
            max_concurrency: 64,
            ..SchedulerConfig::default()
        }
    }

    #[test]
    fn viewport_preempts_lower_priorities() {
        let mut q = BackfillQueue::new(config());
        q.push(job(1, BackgroundIdle, "m"));
        q.push(job(2, ViewportNow, "m"));
        q.push(job(3, CurrentFolder, "m"));
        q.push(job(4, ViewportNow, "m"));
        let batch = q.claim_batch(2, true);
        assert_eq!(ids(&batch), vec![2, 4]);
        let batch = q.claim_batch(64, true);
        assert_eq!(ids(&batch), vec![3, 1]);
    }

    #[test]
    fn fifo_within_each_priority_tier() {
        let mut q = BackfillQueue::new(config());
        q.push(job(1, BackgroundIdle, "m"));
        q.push(job(2, ViewportNow, "m"));
        q.push(job(3, CurrentFolder, "m"));
        q.push(job(4, ViewportNow, "m"));
        q.push(job(5, BackgroundIdle, "m"));
        let batch = q.claim_batch(64, true);
        assert_eq!(ids(&batch), vec![2, 4, 3, 1, 5]);
    }

    #[test]
    fn identical_pushes_are_deduplicated() {
        let mut q = BackfillQueue::new(config());
        q.push(job(7, BackgroundIdle, "wd"));
        q.push(job(7, BackgroundIdle, "wd"));
        assert_eq!(q.len(), 1);
        let batch = q.claim_batch(64, true);
        assert_eq!(ids(&batch), vec![7]);
        assert!(q.is_empty());
    }

    #[test]
    fn push_ignores_job_already_in_flight() {
        let mut q = BackfillQueue::new(config());
        q.push(job(7, BackgroundIdle, "wd"));
        let batch = q.claim_batch(64, true);
        assert_eq!(batch.len(), 1);
        q.push(job(7, BackgroundIdle, "wd"));
        assert_eq!(q.len(), 0);
        q.push(job(7, BackgroundIdle, "other"));
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn different_models_are_not_deduplicated() {
        let mut q = BackfillQueue::new(config());
        q.push(job(1, BackgroundIdle, "a"));
        q.push(job(1, BackgroundIdle, "b"));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn push_promotes_background_job_to_viewport() {
        let mut q = BackfillQueue::new(config());
        q.push(job(1, BackgroundIdle, "m"));
        q.push(job(2, BackgroundIdle, "m"));
        q.push(job(1, ViewportNow, "m"));
        assert_eq!(q.len(), 2);
        let batch = q.claim_batch(64, true);
        assert_eq!(ids(&batch), vec![1, 2]);
        assert_eq!(batch[0].priority, BackfillPriority::ViewportNow);
        assert_eq!(batch[1].priority, BackfillPriority::BackgroundIdle);
    }

    #[test]
    fn promoted_job_queues_behind_existing_higher_tier_jobs() {
        let mut q = BackfillQueue::new(config());
        q.push(job(1, BackgroundIdle, "m"));
        q.push(job(2, ViewportNow, "m"));
        q.push(job(1, ViewportNow, "m"));
        let batch = q.claim_batch(64, true);
        assert_eq!(ids(&batch), vec![2, 1]);
        assert_eq!(batch[1].priority, BackfillPriority::ViewportNow);
    }

    #[test]
    fn lower_priority_duplicate_keeps_existing_job() {
        let mut q = BackfillQueue::new(config());
        q.push(job(1, ViewportNow, "m"));
        q.push(job(1, BackgroundIdle, "m"));
        assert_eq!(q.len(), 1);
        let batch = q.claim_batch(64, true);
        assert_eq!(batch[0].priority, BackfillPriority::ViewportNow);
    }

    #[test]
    fn paused_queue_claims_nothing_until_resumed() {
        let mut q = BackfillQueue::new(config());
        q.push(job(1, ViewportNow, "m"));
        q.pause();
        assert!(q.claim_batch(64, true).is_empty());
        assert!(q.claim_batch(64, false).is_empty());
        q.config_mut().paused = false;
        assert!(!q.is_empty());
        assert_eq!(q.claim_batch(64, true).len(), 1);
        q.push(job(2, ViewportNow, "m"));
        q.pause();
        assert!(q.claim_batch(64, true).is_empty());
        q.resume();
        assert_eq!(q.claim_batch(64, true).len(), 1);
    }

    #[test]
    fn idle_only_blocks_everything_while_host_busy() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            idle_only: true,
            ..config()
        });
        q.push(job(1, ViewportNow, "m"));
        q.push(job(2, CurrentFolder, "m"));
        q.push(job(3, BackgroundIdle, "m"));
        assert!(q.claim_batch(64, false).is_empty());
        assert_eq!(q.len(), 3);
        // During an idle window all tiers run, ViewportNow included.
        let batch = q.claim_batch(64, true);
        assert_eq!(ids(&batch), vec![1, 2, 3]);
    }

    #[test]
    fn non_idle_only_runs_even_while_host_busy() {
        let mut q = BackfillQueue::new(config());
        q.push(job(1, BackgroundIdle, "m"));
        q.push(job(2, ViewportNow, "m"));
        let batch = q.claim_batch(64, false);
        assert_eq!(ids(&batch), vec![2, 1]);
    }

    #[test]
    fn failures_requeue_until_cap_then_dead_letter() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_retries: 2,
            ..config()
        });
        q.push(job(1, BackgroundIdle, "m"));
        for attempt in 1..=2 {
            let batch = q.claim_batch(64, true);
            assert_eq!(batch.len(), 1);
            q.mark_failed(&batch[0]);
            assert_eq!(q.len(), 1, "attempt {attempt} re-queued");
            assert!(q.dead_letter().is_empty());
        }
        let batch = q.claim_batch(64, true);
        q.mark_failed(&batch[0]);
        assert!(q.is_empty());
        assert_eq!(q.dead_letter().len(), 1);
        assert_eq!(q.dead_letter()[0].item_id, ItemId(1));
        assert_eq!(q.progress_snapshot().failed, 1);
    }

    #[test]
    fn max_retries_zero_dead_letters_on_first_failure() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_retries: 0,
            ..config()
        });
        q.push(job(1, BackgroundIdle, "m"));
        let batch = q.claim_batch(64, true);
        q.mark_failed(&batch[0]);
        assert!(q.is_empty());
        assert_eq!(q.dead_letter().len(), 1);
    }

    #[test]
    fn success_clears_retry_history() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_retries: 2,
            ..config()
        });
        q.push(job(1, BackgroundIdle, "m"));
        let batch = q.claim_batch(64, true);
        q.mark_succeeded(&batch[0]);
        // A fresh push of the succeeded job starts a new retry budget:
        // with cap 2 it needs three failures before dead-lettering.
        q.push(job(1, BackgroundIdle, "m"));
        let mut failures = 0;
        loop {
            let batch = q.claim_batch(64, true);
            if batch.is_empty() {
                break;
            }
            q.mark_failed(&batch[0]);
            failures += 1;
        }
        assert_eq!(failures, 3);
        assert_eq!(q.dead_letter().len(), 1);
        assert_eq!(q.progress_snapshot().completed, 1);
    }

    #[test]
    fn marking_unknown_jobs_is_a_no_op() {
        let mut q = BackfillQueue::new(config());
        q.mark_succeeded(&job(1, BackgroundIdle, "m"));
        q.mark_failed(&job(2, BackgroundIdle, "m"));
        assert_eq!(q.progress_snapshot(), BackfillStats::default());
    }

    #[test]
    fn progress_snapshot_tracks_state() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_concurrency: 2,
            max_retries: 1,
            ..config()
        });
        q.push(job(1, BackgroundIdle, "m"));
        q.push(job(2, BackgroundIdle, "m"));
        q.push(job(3, BackgroundIdle, "m"));
        assert_eq!(
            q.progress_snapshot(),
            BackfillStats {
                pending: 3,
                in_flight: 0,
                completed: 0,
                failed: 0
            }
        );
        let batch = q.claim_batch(64, true);
        assert_eq!(batch.len(), 2);
        assert_eq!(
            q.progress_snapshot(),
            BackfillStats {
                pending: 1,
                in_flight: 2,
                completed: 0,
                failed: 0
            }
        );
        q.mark_succeeded(&batch[0]);
        q.mark_succeeded(&batch[1]);
        assert_eq!(
            q.progress_snapshot(),
            BackfillStats {
                pending: 1,
                in_flight: 0,
                completed: 2,
                failed: 0
            }
        );
        let batch = q.claim_batch(64, true);
        q.mark_failed(&batch[0]);
        assert_eq!(q.progress_snapshot().failed, 0);
        let batch = q.claim_batch(64, true);
        q.mark_failed(&batch[0]);
        assert_eq!(
            q.progress_snapshot(),
            BackfillStats {
                pending: 0,
                in_flight: 0,
                completed: 2,
                failed: 1
            }
        );
    }

    #[test]
    fn max_concurrency_bounds_claims() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_concurrency: 2,
            ..config()
        });
        for i in 1..=5 {
            q.push(job(i, BackgroundIdle, "m"));
        }
        let first = q.claim_batch(64, true);
        assert_eq!(first.len(), 2);
        assert!(q.claim_batch(64, true).is_empty());
        q.mark_succeeded(&first[0]);
        let second = q.claim_batch(64, true);
        assert_eq!(second.len(), 1);
        q.mark_failed(&second[0]);
        let third = q.claim_batch(64, true);
        assert_eq!(third.len(), 1);
        assert_eq!(q.progress_snapshot().in_flight, 2);
        assert_eq!(q.progress_snapshot().pending, 2);
    }

    #[test]
    fn checkpoint_round_trip_resumes_work() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_retries: 1,
            ..config()
        });
        q.push(job(1, BackgroundIdle, "m"));
        q.push(job(2, BackgroundIdle, "m"));
        let first = q.claim_batch(64, true);
        q.mark_succeeded(&first[0]);

        let bytes = q.checkpoint().unwrap();
        let mut restored = BackfillQueue::restore(&bytes).unwrap();
        assert_eq!(restored.config(), q.config());
        // Counters carry over; the claimed-but-unfinished job had its worker
        // die with the process, so restore re-queues it and charges one
        // retry attempt (max_retries = 1).
        assert_eq!(
            restored.progress_snapshot(),
            BackfillStats {
                pending: 1,
                in_flight: 0,
                completed: 1,
                failed: 0,
            }
        );
        // The restart consumed the budget, so the next failure after being
        // re-claimed dead-letters the job.
        let batch = restored.claim_batch(64, true);
        assert_eq!(batch.len(), 1);
        restored.mark_failed(&batch[0]);
        assert_eq!(restored.dead_letter().len(), 1);
        assert_eq!(
            restored.progress_snapshot(),
            BackfillStats {
                pending: 0,
                in_flight: 0,
                completed: 1,
                failed: 1,
            }
        );
    }

    #[test]
    fn repeated_restores_consume_budget_and_dead_letter() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_retries: 2,
            ..config()
        });
        q.push(job(1, BackgroundIdle, "m"));
        q.claim_batch(64, true);

        // Each crash-restart counts as one attempt; with a cap of 2 the
        // third restart dead-letters instead of re-queuing forever.
        let mut q = BackfillQueue::restore(&q.checkpoint().unwrap()).unwrap();
        assert_eq!(q.progress_snapshot().pending, 1);
        q.claim_batch(64, true);

        let mut q = BackfillQueue::restore(&q.checkpoint().unwrap()).unwrap();
        assert_eq!(q.progress_snapshot().pending, 1);
        q.claim_batch(64, true);

        let q = BackfillQueue::restore(&q.checkpoint().unwrap()).unwrap();
        assert!(q.is_empty());
        assert_eq!(q.dead_letter().len(), 1);
        assert_eq!(q.progress_snapshot().failed, 1);
    }

    #[test]
    fn restored_checkpoint_rejects_garbage() {
        assert!(BackfillQueue::restore(b"not a queue").is_err());
    }

    #[test]
    fn retry_dead_letter_requeues_failed_jobs_with_fresh_retry_budget() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_retries: 1,
            ..config()
        });
        q.push(job(1, BackgroundIdle, "ocr"));
        q.push(job(2, CurrentFolder, "ocr"));

        // Exhaust retries for both items.
        for _ in 0..2 {
            let batch = q.claim_batch(2, true);
            for j in &batch {
                q.mark_failed(j);
            }
        }
        assert!(q.is_empty());
        assert_eq!(q.dead_letter().len(), 2);
        assert_eq!(q.progress_snapshot().failed, 2);

        // Retry moves both back to pending and resets failed counter.
        let retried = q.retry_dead_letter();
        assert_eq!(retried, 2);
        assert!(q.dead_letter().is_empty());
        assert_eq!(q.progress_snapshot().failed, 0);
        assert_eq!(q.progress_snapshot().pending, 2);

        // Item 2 (higher priority) gets a fresh retry budget (needs 2 failures to dead-letter again).
        let first = q.claim_batch(1, true);
        assert_eq!(first[0].item_id, ItemId(2));
        q.mark_failed(&first[0]);
        assert!(
            q.dead_letter().is_empty(),
            "first failure after retry must re-queue"
        );
        let second = q.claim_batch(1, true);
        assert_eq!(second[0].item_id, ItemId(2));
        q.mark_succeeded(&second[0]);
        assert_eq!(q.progress_snapshot().completed, 1);
    }

    #[test]
    fn reset_for_reindex_clears_pending_dead_letter_and_counters_safely() {
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_retries: 0,
            ..config()
        });
        q.push(job(1, BackgroundIdle, "ocr"));
        q.push(job(2, BackgroundIdle, "ocr"));
        q.push(job(3, BackgroundIdle, "ocr"));

        let claimed = q.claim_batch(2, true);
        q.mark_succeeded(&claimed[0]);
        // claimed[1] stays in_flight while job 3 stays pending.
        q.push(job(4, BackgroundIdle, "ocr"));
        let fail_batch = q.claim_batch(1, true);
        q.mark_failed(&fail_batch[0]);
        assert_eq!(q.progress_snapshot().failed, 1);

        q.reset_for_reindex();
        assert_eq!(q.progress_snapshot().pending, 0);
        assert_eq!(q.progress_snapshot().completed, 0);
        assert_eq!(q.progress_snapshot().failed, 0);
        assert!(q.dead_letter().is_empty());
        assert_eq!(q.progress_snapshot().in_flight, 1);

        // In-flight worker can still release cleanly.
        q.mark_succeeded(&claimed[1]);
        assert_eq!(q.progress_snapshot().in_flight, 0);
    }
}
