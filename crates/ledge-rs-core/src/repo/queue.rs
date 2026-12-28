//! The merge queue (design 0019): merges into one branch wait here, and one
//! publisher task per busy branch publishes them in batches, one commit per
//! merge, with one compare-and-swap per batch.
//!
//! Merges are prepared concurrently by their callers (`merge.rs`); only the
//! publish step is serialized, per branch and per process ([`Inner`]'s
//! queues are shared by every handle of a repository). Other processes still
//! race on the CAS, which keeps that safe.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::Repository;
use super::merge::Prepared;
use crate::error::{Error, Result};
use crate::id::CommitId;
use crate::model::BranchState;
use crate::store::Version;

/// Limits of the merge queue (design 0019, "Limits").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeQueueOptions {
    /// Merges waiting per branch; more are refused with `concurrent-update`.
    pub max_waiting: usize,
    /// Changed paths waiting per branch (their sum): bounds the queue's
    /// memory. A larger merge is still admitted into an empty queue.
    pub max_waiting_paths: usize,
    /// How long a merge may wait before a batch takes it; then it fails
    /// with `concurrent-update`, and nothing changed.
    pub max_wait: Duration,
    /// Merges per batch (one compare-and-swap).
    pub batch_max_merges: usize,
    /// Changed paths per batch; a larger merge forms a batch of its own.
    pub batch_max_paths: usize,
}

impl Default for MergeQueueOptions {
    fn default() -> Self {
        Self {
            max_waiting: 256,
            max_waiting_paths: 1_000_000,
            max_wait: Duration::from_secs(30),
            batch_max_merges: 32,
            batch_max_paths: 100_000,
        }
    }
}

impl MergeQueueOptions {
    /// Check the limits: each must be at least 1 (#371). With a batch of 0
    /// merges, no merge would ever be published, and with no room or no
    /// time to wait, every merge would be refused.
    ///
    /// # Errors
    /// [`Error::Invalid`] naming the first limit that is 0.
    pub fn validate(&self) -> Result<()> {
        let limits = [
            ("max_waiting", self.max_waiting),
            ("max_waiting_paths", self.max_waiting_paths),
            ("batch_max_merges", self.batch_max_merges),
            ("batch_max_paths", self.batch_max_paths),
        ];
        if let Some((name, _)) = limits.iter().find(|(_, v)| *v == 0) {
            return Err(Error::Invalid {
                what: format!("merge queue limit {name} (must be at least 1)").into(),
                value: "0".into(),
            });
        }
        if self.max_wait.is_zero() {
            return Err(Error::Invalid {
                what: "merge queue limit max_wait (must be more than 0)".into(),
                value: format!("{:?}", self.max_wait),
            });
        }
        Ok(())
    }
}

/// Why the queue refused a merge (it then fails with `concurrent-update`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueRejection {
    /// [`MergeQueueOptions::max_waiting`] merges were already waiting.
    Full,
    /// Admitting it would exceed [`MergeQueueOptions::max_waiting_paths`].
    Paths,
    /// It waited [`MergeQueueOptions::max_wait`] without being published.
    Deadline,
}

impl QueueRejection {
    /// The label used in metrics: `full`, `paths` or `deadline`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Paths => "paths",
            Self::Deadline => "deadline",
        }
    }
}

/// Told what the merge queue does, for metrics (design 0019,
/// "Observability"). Every method has an empty default.
pub trait QueueObserver: Send + Sync + fmt::Debug {
    /// `n` merges are now waiting for `branch` (reported when one is queued
    /// and when a batch is taken, so a gauge goes up and down).
    fn waiting(&self, repo: &str, branch: &str, n: usize) {
        let _ = (repo, branch, n);
    }
    /// A batch of `merges` merges was published with one compare-and-swap.
    fn published(&self, repo: &str, branch: &str, merges: usize) {
        let _ = (repo, branch, merges);
    }
    /// A merge waited `wait` from being queued to being published.
    fn waited(&self, repo: &str, branch: &str, wait: Duration) {
        let _ = (repo, branch, wait);
    }
    /// A merge was refused.
    fn rejected(&self, repo: &str, branch: &str, why: QueueRejection) {
        let _ = (repo, branch, why);
    }
    /// A compare-and-swap on `branch` lost and was retried.
    fn cas_retried(&self, repo: &str, branch: &str) {
        let _ = (repo, branch);
    }
    /// A batch kept losing to another process, and asked for a turn (design
    /// 0025).
    fn turn_requested(&self, repo: &str, branch: &str) {
        let _ = (repo, branch);
    }
    /// The publisher left `branch` to another process that had asked for a
    /// turn, for `wait`.
    fn yielded(&self, repo: &str, branch: &str, wait: Duration) {
        let _ = (repo, branch, wait);
    }
}

/// A queued merge and where its result goes.
pub(super) struct Waiting {
    pub(super) merge: Prepared,
    pub(super) reply: oneshot::Sender<Result<CommitId>>,
    pub(super) queued: Instant,
}

/// One branch's queue.
#[derive(Default)]
struct BranchQueue {
    waiting: VecDeque<Waiting>,
    /// Sum of the waiting merges' changed paths.
    paths: usize,
    /// Whether a publisher task is running for this branch.
    running: bool,
    /// The head the publisher last published, so the next batch can skip
    /// reading the branch. A stale one only makes the CAS fail.
    head: Option<(BranchState, Version)>,
}

/// The queues of every branch of a repository (in `Inner`).
#[derive(Default)]
pub(super) struct Queues {
    branches: Mutex<HashMap<String, BranchQueue>>,
}

impl fmt::Debug for Queues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Queues").finish_non_exhaustive()
    }
}

impl Queues {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, BranchQueue>> {
        self.branches.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A batch taken from the queue, and the head it starts from, if known.
pub(super) struct Batch {
    pub(super) members: Vec<Waiting>,
    pub(super) head: Option<(BranchState, Version)>,
}

impl Repository {
    fn queue_options(&self) -> &MergeQueueOptions {
        &self.inner.opts.merge_queue
    }

    fn queue_observer(&self) -> Option<&Arc<dyn QueueObserver>> {
        self.inner.opts.queue_observer.as_ref()
    }

    pub(super) fn observe_queue(&self, f: impl FnOnce(&dyn QueueObserver, &str)) {
        if let Some(o) = self.queue_observer() {
            f(o.as_ref(), &self.inner.opts.name);
        }
    }

    /// Queue a prepared merge into `dest` and wait for its batch to be
    /// published (or for the queue to refuse it).
    pub(super) async fn enqueue(&self, dest: &str, merge: Prepared) -> Result<CommitId> {
        let (reply, result) = oneshot::channel();
        let paths = merge.paths();
        let start = {
            let opts = self.queue_options();
            let mut all = self.inner.queues.lock();
            let q = all.entry(dest.to_owned()).or_default();
            let refused = if q.waiting.len() >= opts.max_waiting {
                Some(QueueRejection::Full)
            } else if !q.waiting.is_empty() && q.paths + paths > opts.max_waiting_paths {
                Some(QueueRejection::Paths)
            } else {
                None
            };
            if let Some(why) = refused {
                drop(all);
                self.observe_queue(|o, repo| o.rejected(repo, dest, why));
                return Err(Error::ConcurrentUpdate(dest.into()));
            }
            q.paths += paths;
            q.waiting.push_back(Waiting {
                merge,
                reply,
                queued: Instant::now(),
            });
            let n = q.waiting.len();
            let start = !q.running;
            q.running = true;
            drop(all);
            self.observe_queue(|o, repo| o.waiting(repo, dest, n));
            start
        };
        if start {
            let publisher = self.clone();
            let dest = dest.to_owned();
            tokio::spawn(async move { publisher.publish_queue(&dest).await });
        }
        match result.await {
            Ok(r) => r,
            // The publisher stopped without answering (it panicked). Its
            // last batch may or may not have been published, so promise
            // nothing: not `ConcurrentUpdate`, which says nothing ran (#370).
            Err(_) => Err(super::publish::unknown_outcome(format!(
                "the merge queue of branch {dest} stopped before answering; the merge may have landed"
            ))),
        }
    }

    /// The publisher: publish `dest`'s queue in batches until it is empty.
    async fn publish_queue(&self, dest: &str) {
        let _running = Running { repo: self, dest };
        while let Some(batch) = self.take_batch(dest) {
            let (published, requeue) = self.publish_batch(dest, batch).await;
            let mut all = self.inner.queues.lock();
            let q = all.entry(dest.to_owned()).or_default();
            if published.is_some() {
                q.head = published;
            }
            // Merges to retry (after a backed-out batch) go first, in order.
            for w in requeue.into_iter().rev() {
                q.paths += w.merge.paths();
                q.waiting.push_front(w);
            }
        }
    }

    /// The next batch: merges from the front, oldest first, up to the batch
    /// limits, skipping cancelled ones and failing expired ones. `None` when
    /// the queue is empty, which also ends the publisher.
    fn take_batch(&self, dest: &str) -> Option<Batch> {
        let opts = self.queue_options().clone();
        let mut expired = Vec::new();
        let mut all = self.inner.queues.lock();
        let q = all.get_mut(dest)?;
        let mut members: Vec<Waiting> = Vec::new();
        let mut paths = 0;
        while let Some(w) = q.waiting.front() {
            if w.reply.is_closed() {
                // Its caller gave up (a cancelled request): never publish it.
                let w = q.waiting.pop_front().expect("front");
                q.paths -= w.merge.paths();
                continue;
            }
            if w.queued.elapsed() > opts.max_wait {
                let w = q.waiting.pop_front().expect("front");
                q.paths -= w.merge.paths();
                expired.push(w);
                continue;
            }
            let p = w.merge.paths();
            let fits = members.len() < opts.batch_max_merges
                && (members.is_empty() || paths + p <= opts.batch_max_paths);
            if !fits {
                break;
            }
            let w = q.waiting.pop_front().expect("front");
            q.paths -= p;
            paths += p;
            members.push(w);
        }
        let left = q.waiting.len();
        let batch = if members.is_empty() {
            q.running = false;
            if q.waiting.is_empty() {
                all.remove(dest);
            }
            None
        } else {
            Some(Batch {
                members,
                head: q.head.take(),
            })
        };
        drop(all);
        self.observe_queue(|o, repo| o.waiting(repo, dest, left));
        for w in expired {
            self.observe_queue(|o, repo| o.rejected(repo, dest, QueueRejection::Deadline));
            let _ = w.reply.send(Err(Error::ConcurrentUpdate(dest.into())));
        }
        batch
    }
}

/// If a branch's publisher panics, marks it stopped and drops its waiting
/// merges (their callers get an error), so the next merge starts a new one.
/// A normal exit is `take_batch`'s job: it stops the publisher under the
/// lock, where no new merge can slip in between.
struct Running<'a> {
    repo: &'a Repository,
    dest: &'a str,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let mut all = self.repo.inner.queues.lock();
        all.remove(self.dest);
    }
}
