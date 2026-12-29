//! Idle/batched AI backfill scheduler (D10): a priority queue with
//! preemption (`ViewportNow` > `CurrentFolder` > `BackgroundIdle`), dedup and
//! priority promotion by `(item_id, model_id)`, a retry cap with a dead
//! letter, progress statistics, and resumable checkpoints.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use phoenix_core::{ItemId, PhoenixError, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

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

/// A pending job with its FIFO sequence number, used for checkpoint serialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct QueuedJob {
    job: BackfillJob,
    seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueuedEntry {
    item_id: ItemId,
    model_id: Arc<str>,
    priority: BackfillPriority,
    seq: u64,
}

type JobKey = (ItemId, Arc<str>);

fn make_key(item_id: ItemId, model_id: &str) -> JobKey {
    (item_id, Arc::from(model_id))
}

fn serialize_job_key(item_id: ItemId, model_id: &str) -> String {
    format!("{}:{model_id}", item_id.0)
}

fn parse_job_key(raw: &str) -> Option<JobKey> {
    let (id_str, model) = raw.split_once(':')?;
    let id = id_str.parse::<u32>().ok()?;
    Some((ItemId(id), Arc::from(model)))
}

#[derive(Debug, Serialize, Deserialize)]
struct BackfillQueueSnapshot {
    config: SchedulerConfig,
    pending: Vec<QueuedJob>,
    in_flight: Vec<BackfillJob>,
    attempts: HashMap<String, u32>,
    dead_letter: Vec<BackfillJob>,
    completed: u64,
    failed: u64,
    next_seq: u64,
}

/// Priority backfill queue with O(1) amortized dedup, promotion, retry cap, and checkpoints.
#[derive(Debug, Clone)]
pub struct BackfillQueue {
    config: SchedulerConfig,
    viewport: VecDeque<QueuedEntry>,
    current_folder: VecDeque<QueuedEntry>,
    background_idle: VecDeque<QueuedEntry>,
    /// Live pending jobs mapped to their current `(priority, seq)`. Entries remaining in a lower
    /// tier's deque after a priority promotion have a mismatched `(priority, seq)` and are lazily
    /// skipped on pop.
    pending_index: HashMap<JobKey, (BackfillPriority, u64)>,
    /// Currently claimed jobs keyed by `(item_id, model_id)`.
    in_flight: HashMap<JobKey, BackfillJob>,
    /// Failures so far for every job that is pending or in flight.
    attempts: HashMap<JobKey, u32>,
    /// Jobs that exhausted `max_retries` and will not be re-run.
    dead_letter: Vec<BackfillJob>,
    completed: u64,
    failed: u64,
    next_seq: u64,
}

impl Serialize for BackfillQueue {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut pending = Vec::with_capacity(self.pending_index.len());
        for deque in [&self.viewport, &self.current_folder, &self.background_idle] {
            for entry in deque {
                let key = (entry.item_id, Arc::clone(&entry.model_id));
                if self.pending_index.get(&key) == Some(&(entry.priority, entry.seq)) {
                    pending.push(QueuedJob {
                        job: BackfillJob {
                            item_id: entry.item_id,
                            priority: entry.priority,
                            model_id: entry.model_id.to_string(),
                        },
                        seq: entry.seq,
                    });
                }
            }
        }
        let mut in_flight: Vec<BackfillJob> = self.in_flight.values().cloned().collect();
        in_flight.sort_by(|a, b| {
            a.item_id
                .cmp(&b.item_id)
                .then_with(|| a.model_id.cmp(&b.model_id))
        });
        let attempts = self
            .attempts
            .iter()
            .map(|((item_id, model_id), &count)| (serialize_job_key(*item_id, model_id), count))
            .collect();
        let snapshot = BackfillQueueSnapshot {
            config: self.config,
            pending,
            in_flight,
            attempts,
            dead_letter: self.dead_letter.clone(),
            completed: self.completed,
            failed: self.failed,
            next_seq: self.next_seq,
        };
        snapshot.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BackfillQueue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let mut snapshot = BackfillQueueSnapshot::deserialize(deserializer)?;
        snapshot.pending.sort_by(|a, b| {
            b.job
                .priority
                .rank()
                .cmp(&a.job.priority.rank())
                .then(a.seq.cmp(&b.seq))
        });
        let mut queue = Self::new(snapshot.config);
        queue.completed = snapshot.completed;
        queue.failed = snapshot.failed;
        queue.next_seq = snapshot.next_seq;
        queue.dead_letter = snapshot.dead_letter;
        for (raw_key, count) in snapshot.attempts {
            if let Some(key) = parse_job_key(&raw_key) {
                queue.attempts.insert(key, count);
            }
        }
        for job in snapshot.in_flight {
            let key = make_key(job.item_id, &job.model_id);
            queue.in_flight.insert(key, job);
        }
        for queued in snapshot.pending {
            let key = make_key(queued.job.item_id, &queued.job.model_id);
            if queue.in_flight.contains_key(&key) {
                continue;
            }
            if let Some(&(existing_prio, _)) = queue.pending_index.get(&key)
                && queued.job.priority.rank() <= existing_prio.rank()
            {
                continue;
            }
            queue.enqueue_pending_entry(key, queued.job.priority, queued.seq);
            queue.next_seq = queue.next_seq.max(queued.seq.saturating_add(1));
        }
        Ok(queue)
    }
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
            viewport: VecDeque::new(),
            current_folder: VecDeque::new(),
            background_idle: VecDeque::new(),
            pending_index: HashMap::new(),
            in_flight: HashMap::new(),
            attempts: HashMap::new(),
            dead_letter: Vec::new(),
            completed: 0,
            failed: 0,
            next_seq: 0,
        }
    }

    fn enqueue_pending_entry(&mut self, key: JobKey, priority: BackfillPriority, seq: u64) {
        let entry = QueuedEntry {
            item_id: key.0,
            model_id: Arc::clone(&key.1),
            priority,
            seq,
        };
        self.pending_index.insert(key, (priority, seq));
        match priority {
            BackfillPriority::ViewportNow => self.viewport.push_back(entry),
            BackfillPriority::CurrentFolder => self.current_folder.push_back(entry),
            BackfillPriority::BackgroundIdle => self.background_idle.push_back(entry),
        }
    }

    fn total_deque_len(&self) -> usize {
        self.viewport.len() + self.current_folder.len() + self.background_idle.len()
    }

    fn compact_deques(&mut self) {
        if self.pending_index.is_empty() {
            self.viewport.clear();
            self.current_folder.clear();
            self.background_idle.clear();
            return;
        }
        let threshold = self.pending_index.len().saturating_mul(4).max(64);
        if self.total_deque_len() <= threshold {
            return;
        }
        let index = &self.pending_index;
        for deque in [
            &mut self.viewport,
            &mut self.current_folder,
            &mut self.background_idle,
        ] {
            deque.retain(|entry| {
                let key = (entry.item_id, Arc::clone(&entry.model_id));
                index.get(&key) == Some(&(entry.priority, entry.seq))
            });
        }
    }

    fn pop_next_pending(&mut self) -> Option<(JobKey, BackfillJob)> {
        for tier in [
            BackfillPriority::ViewportNow,
            BackfillPriority::CurrentFolder,
            BackfillPriority::BackgroundIdle,
        ] {
            let deque = match tier {
                BackfillPriority::ViewportNow => &mut self.viewport,
                BackfillPriority::CurrentFolder => &mut self.current_folder,
                BackfillPriority::BackgroundIdle => &mut self.background_idle,
            };
            while let Some(entry) = deque.pop_front() {
                let key = (entry.item_id, Arc::clone(&entry.model_id));
                if self.pending_index.get(&key) == Some(&(entry.priority, entry.seq)) {
                    self.pending_index.remove(&key);
                    self.compact_deques();
                    let job = BackfillJob {
                        item_id: entry.item_id,
                        priority: entry.priority,
                        model_id: entry.model_id.to_string(),
                    };
                    return Some((key, job));
                }
            }
        }
        self.compact_deques();
        None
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
    /// Jobs are deduplicated in O(1) amortized time by `(item_id, model_id)`:
    /// * a job already in flight is ignored (its current run covers it);
    /// * a duplicate of a pending job is ignored unless its priority is
    ///   higher, in which case the pending job is promoted — e.g. a
    ///   `BackgroundIdle` job scrolled into view becomes `ViewportNow` —
    ///   and moves to the back of its (new) tier, keeping a single live entry.
    pub fn push(&mut self, job: BackfillJob) {
        let key = make_key(job.item_id, &job.model_id);
        if self.in_flight.contains_key(&key) {
            return;
        }
        if let Some(&(existing_prio, _)) = self.pending_index.get(&key) {
            if job.priority.rank() > existing_prio.rank() {
                let seq = self.next_seq;
                self.next_seq += 1;
                self.enqueue_pending_entry(key, job.priority, seq);
                self.compact_deques();
            }
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.enqueue_pending_entry(key, job.priority, seq);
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
        if capacity == 0 || self.pending_index.is_empty() {
            return Vec::new();
        }
        let take = capacity.min(self.pending_index.len());
        let mut claimed = Vec::with_capacity(take);
        while claimed.len() < take {
            let Some((key, job)) = self.pop_next_pending() else {
                break;
            };
            self.in_flight.insert(key.clone(), job.clone());
            self.attempts.entry(key).or_insert(0);
            claimed.push(job);
        }
        claimed
    }

    /// Record `job` as completed successfully.
    pub fn mark_succeeded(&mut self, job: &BackfillJob) {
        let Some(key) = self.remove_in_flight(job) else {
            return;
        };
        self.attempts.remove(&key);
        self.completed += 1;
    }

    /// Releases an in-flight `job` without changing `completed` or `failed` counters (used when
    /// a library re-index invalidates results that were extracted before the clear).
    pub fn discard_in_flight(&mut self, job: &BackfillJob) {
        let Some(key) = self.remove_in_flight(job) else {
            return;
        };
        self.attempts.remove(&key);
    }

    /// Record `job` as failed: it is re-queued at the back of its tier until
    /// it has failed `max_retries` times, then moved to the dead letter.
    pub fn mark_failed(&mut self, job: &BackfillJob) {
        let Some(key) = self.remove_in_flight(job) else {
            return;
        };
        let attempts = self.attempts.remove(&key).unwrap_or(0) + 1;
        if attempts > self.config.max_retries {
            self.dead_letter.push(job.clone());
            self.failed += 1;
        } else {
            self.attempts.insert(key.clone(), attempts);
            let seq = self.next_seq;
            self.next_seq += 1;
            self.enqueue_pending_entry(key, job.priority, seq);
        }
    }

    /// Current queue counters.
    pub fn progress_snapshot(&self) -> BackfillStats {
        BackfillStats {
            pending: self.pending_index.len(),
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
            let key = make_key(job.item_id, &job.model_id);
            if !self.in_flight.contains_key(&key) {
                self.attempts.remove(&key);
                let before = self.pending_index.len();
                self.push(job);
                if self.pending_index.len() > before {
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
        self.viewport.clear();
        self.current_folder.clear();
        self.background_idle.clear();
        self.pending_index.clear();
        self.dead_letter.clear();
        self.completed = 0;
        self.failed = 0;
        self.attempts.retain(|k, _| self.in_flight.contains_key(k));
    }

    /// Jobs still waiting to be claimed.
    pub fn len(&self) -> usize {
        self.pending_index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending_index.is_empty()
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
        let mut interrupted: Vec<(JobKey, BackfillJob)> = queue.in_flight.drain().collect();
        interrupted.sort_by(|(_, a), (_, b)| {
            a.item_id
                .cmp(&b.item_id)
                .then_with(|| a.model_id.cmp(&b.model_id))
        });
        for (key, job) in interrupted {
            let attempts = queue.attempts.remove(&key).unwrap_or(0) + 1;
            if attempts > queue.config.max_retries {
                queue.dead_letter.push(job);
                queue.failed += 1;
                continue;
            }
            queue.attempts.insert(key.clone(), attempts);
            let seq = queue.next_seq;
            queue.next_seq += 1;
            queue.enqueue_pending_entry(key, job.priority, seq);
        }
        Ok(queue)
    }

    /// Drop `job` from the in-flight set; returns its key if it was present.
    fn remove_in_flight(&mut self, job: &BackfillJob) -> Option<JobKey> {
        let key = make_key(job.item_id, &job.model_id);
        self.in_flight.remove(&key).map(|_| key)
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

    #[test]
    fn large_queue_push_promote_and_claim_is_fast_and_ordered() {
        const N: u32 = 25_000;
        let mut q = BackfillQueue::new(SchedulerConfig {
            max_concurrency: 16,
            ..config()
        });
        for i in 0..N {
            let prio = match i % 10 {
                0 => ViewportNow,
                1 | 2 => CurrentFolder,
                _ => BackgroundIdle,
            };
            q.push(job(i, prio, "ocr"));
        }
        // Duplicates at same/lower priority must not grow the queue.
        for i in 0..500 {
            q.push(job(i, BackgroundIdle, "ocr"));
        }
        // Promote several BackgroundIdle items (3, 13, 23) to ViewportNow.
        for promoted in [3, 13, 23] {
            q.push(job(promoted, ViewportNow, "ocr"));
        }
        assert_eq!(q.len(), N as usize);

        let mut seen = Vec::with_capacity(N as usize);
        let mut prev_rank = u8::MAX;
        while !q.is_empty() {
            let batch = q.claim_batch(8, true);
            assert!(!batch.is_empty());
            for j in &batch {
                let rank = j.priority.rank();
                assert!(
                    rank <= prev_rank,
                    "priority order violated: {rank} after {prev_rank}"
                );
                prev_rank = rank;
                seen.push(j.item_id.0);
                q.mark_succeeded(j);
            }
        }
        assert_eq!(seen.len(), N as usize);
        assert_eq!(q.progress_snapshot().completed, u64::from(N));
        // Promoted items appear right at the tail of the ViewportNow tier (after initial viewport items).
        let viewport_count = (0..N).filter(|i| i % 10 == 0).count();
        assert_eq!(&seen[viewport_count..viewport_count + 3], &[3, 13, 23]);
    }

    #[test]
    fn repeated_push_promote_finish_cycles_do_not_leak_tombstones() {
        let mut q = BackfillQueue::new(config());
        for i in 0..6_000u32 {
            q.push(job(i, BackgroundIdle, "ocr"));
            q.push(job(i, CurrentFolder, "ocr"));
            q.push(job(i, ViewportNow, "ocr"));
            let batch = q.claim_batch(1, true);
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].item_id, ItemId(i));
            q.mark_succeeded(&batch[0]);
            assert_eq!(
                q.total_deque_len(),
                0,
                "deques must clear tombstones once pending_index empties (cycle {i})"
            );
        }
        assert!(q.is_empty());
        assert_eq!(q.total_deque_len(), 0);
        assert_eq!(q.progress_snapshot().completed, 6_000);
    }
}
