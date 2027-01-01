//! Automatic background staging compaction (design 0026, #39).
//!
//! Counts staged writes accepted by this replica per `(repo, branch)` since the
//! branch's last seal. When the count reaches `threshold`, one background
//! compaction task is spawned per branch. The counter is approximate and
//! per-replica; missed or doubled compactions cost work, never correctness.
//!
//! Off by default (`threshold == 0`) until measured on real S3.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::AppState;

/// Per-replica counter and single-flight tracker for background compaction.
#[derive(Debug, Default)]
pub struct AutoCompactor {
    threshold: usize,
    counts: Mutex<HashMap<(String, String), usize>>,
    in_flight: Arc<Mutex<HashSet<(String, String)>>>,
}

/// Removes a branch from `in_flight` when the spawned task finishes or panics.
struct InFlightGuard {
    in_flight: Arc<Mutex<HashSet<(String, String)>>>,
    key: (String, String),
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl AutoCompactor {
    /// Disabled compactor (never triggers automatic background compaction).
    #[must_use]
    pub fn disabled() -> Self {
        Self::new(0)
    }

    /// Trigger background compaction after `threshold` staged writes per branch
    /// (`0` disables automatic compaction).
    #[must_use]
    pub fn new(threshold: usize) -> Self {
        Self {
            threshold,
            counts: Mutex::default(),
            in_flight: Arc::default(),
        }
    }

    /// Record `n` accepted staged writes on `(repo, branch)`, spawning a
    /// background compaction task when the threshold is reached and none is
    /// already running for that branch.
    pub fn record_writes(&self, state: &Arc<AppState>, repo: &str, branch: &str, n: usize) {
        if self.threshold == 0 || n == 0 {
            return;
        }
        let key = (repo.to_owned(), branch.to_owned());
        let should_spawn = {
            let mut counts = self
                .counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let total = counts.entry(key.clone()).or_default();
            *total = total.saturating_add(n);
            if *total < self.threshold {
                false
            } else {
                let mut in_flight = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if in_flight.insert(key.clone()) {
                    *total = 0;
                    true
                } else {
                    false
                }
            }
        };
        if !should_spawn {
            return;
        }
        let state = state.clone();
        let in_flight = self.in_flight.clone();
        let repo_name = key.0.clone();
        let branch_name = key.1.clone();
        tokio::spawn(async move {
            let _guard = InFlightGuard { in_flight, key };
            match state.catalog.get(&repo_name).await {
                Ok(r) => {
                    if let Err(e) = r.compact(&branch_name).await {
                        tracing::warn!(
                            repo = %repo_name,
                            branch = %branch_name,
                            error = %e,
                            "automatic staging compaction failed"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        repo = %repo_name,
                        branch = %branch_name,
                        error = %e,
                        "automatic staging compaction could not open repository"
                    );
                }
            }
        });
    }

    /// Clear the write counter for `(repo, branch)` after a seal, reset, or delete.
    pub fn reset_count(&self, repo: &str, branch: &str) {
        if self.threshold == 0 {
            return;
        }
        self.counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(repo.to_owned(), branch.to_owned()));
    }

    /// Clear all write counters for `repo` after the repository is deleted.
    pub fn reset_repo(&self, repo: &str) {
        if self.threshold == 0 {
            return;
        }
        self.counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(r, _), _| r != repo);
    }
}
