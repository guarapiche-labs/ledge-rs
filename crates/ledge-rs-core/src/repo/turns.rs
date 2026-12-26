//! Turn requests (design 0025): publishers in several processes that race on
//! one branch's compare-and-swap take turns, instead of the last winner
//! winning again.
//!
//! A publisher whose batch lost twice in a row puts an empty object under
//! `_ledge/queue/<branch>/`. Every batch lists that prefix during its round
//! of writes. A publisher that finds another's request waits once, after its
//! own batch has landed, until that request is gone: the other's batch has
//! landed then. (Waiting until the branch moves isn't enough: with three
//! publishers, two would move it for each other while the third starves.)
//!
//! Requests only change **when** a compare-and-swap is tried, never what it
//! publishes. A lost, stale or unseen one costs fairness and nothing else, so
//! errors here are ignored.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::Instant;

use super::Repository;
use crate::store::Store;

/// Compare-and-swaps a batch loses in a row before it asks for a turn.
pub(super) const ASK_AFTER: usize = 2;
/// A request is replaced this often while its batch keeps trying...
const RENEW: Duration = Duration::from_millis(1500);
/// ...so one that an observer has watched for this long has no one behind it.
const STALE: Duration = Duration::from_secs(2);
/// An observer deletes a request it has watched for this long.
const CLEAN_UP: Duration = Duration::from_secs(10);
/// The longest wait for the requesters' batches. It ends as soon as they have
/// landed, so this only has to be longer than an attempt or two of theirs
/// (each rebases up to a whole batch), or the turn is over before they can
/// use it. After this long, a crashed one's request is stale anyway.
const YIELD: Duration = STALE;
/// How often the requests are listed during that wait.
const POLL: Duration = Duration::from_millis(30);

/// What this process knows of the turns of a repository's branches.
#[derive(Debug)]
pub(super) struct Turns {
    /// Names this process's requests.
    publisher: String,
    /// Requests by branch: when this process first saw each. Ages are only
    /// ever measured here, on one monotonic clock: hosts' clocks differ.
    seen: Mutex<HashMap<String, HashMap<String, Instant>>>,
}

impl Default for Turns {
    fn default() -> Self {
        Self {
            publisher: new_id(),
            seen: Mutex::default(),
        }
    }
}

fn new_id() -> String {
    ulid::Ulid::generate().to_string().to_lowercase()
}

/// Where a branch's requests are; a hash, so its name never shapes a key.
fn prefix(branch: &str) -> String {
    let hash = blake3::hash(branch.as_bytes()).to_hex();
    format!("_ledge/queue/{}", &hash[..32])
}

impl Turns {
    fn seen(&self) -> MutexGuard<'_, HashMap<String, HashMap<String, Instant>>> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note a listing of `branch`'s requests: the other publishers waiting
    /// for a turn, and the keys left behind by crashed ones.
    fn observe(&self, branch: &str, keys: Vec<String>) -> (HashSet<String>, Vec<String>) {
        let now = Instant::now();
        let mut all = self.seen();
        let known = all.remove(branch).unwrap_or_default();
        let mut waiting = HashSet::new();
        let mut dead = Vec::new();
        let mut current = HashMap::new();
        for key in keys {
            let name = key.rsplit('/').next().unwrap_or_default();
            if name.starts_with(&self.publisher) {
                continue;
            }
            let first = known.get(&key).copied().unwrap_or(now);
            let watched = now - first;
            if watched < STALE {
                let publisher = name.split('-').next().unwrap_or_default();
                waiting.insert(publisher.to_owned());
            }
            if watched >= CLEAN_UP {
                dead.push(key.clone());
            }
            current.insert(key, first);
        }
        // Only the latest listing's keys are kept, so this doesn't grow.
        if !current.is_empty() {
            all.insert(branch.to_owned(), current);
        }
        (waiting, dead)
    }
}

/// A request for a turn, kept alive until it is dropped.
pub(super) struct Request {
    _done: oneshot::Sender<()>,
}

impl Request {
    /// Ask for a turn on `branch`. A task writes the request, renews it, and
    /// deletes it once this is dropped, also when the publisher panics.
    fn new(store: Store, publisher: &str, branch: &str) -> Self {
        let (done, mut finished) = oneshot::channel::<()>();
        let base = format!("{}/{publisher}", prefix(branch));
        tokio::spawn(async move {
            let mut held: Option<String> = None;
            loop {
                // The new one first: there is always one to be seen.
                let key = format!("{base}-{}", new_id());
                let _ = store.put(&key, bytes::Bytes::new()).await;
                if let Some(old) = held.replace(key) {
                    let _ = store.delete(&old).await;
                }
                if tokio::time::timeout(RENEW, &mut finished).await.is_ok() {
                    break;
                }
            }
            if let Some(key) = held {
                let _ = store.delete(&key).await;
            }
        });
        Self { _done: done }
    }
}

impl Repository {
    /// Ask the other publishers of `branch` for a turn.
    pub(super) fn ask_for_turn(&self, branch: &str) -> Request {
        self.observe_queue(|o, repo| o.turn_requested(repo, branch));
        let turns = &self.inner.turns;
        Request::new(self.inner.store.clone(), &turns.publisher, branch)
    }

    /// The other publishers waiting for a turn on `branch`: one listing,
    /// usually empty.
    pub(super) async fn turns_wanted(&self, branch: &str) -> HashSet<String> {
        let store = &self.inner.store;
        let Ok(keys) = store.list(&prefix(branch)).await else {
            return HashSet::new();
        };
        let (waiting, dead) = self.inner.turns.observe(branch, keys);
        for key in dead {
            let _ = store.delete(&key).await;
        }
        waiting
    }

    /// Leave `branch` to the publishers that asked, `waiting`: until all of
    /// them have withdrawn their requests, for at most [`YIELD`].
    pub(super) async fn yield_turn(&self, branch: &str, waiting: &HashSet<String>) {
        let start = Instant::now();
        while start.elapsed() < YIELD {
            tokio::time::sleep(POLL).await;
            if self.turns_wanted(branch).await.is_disjoint(waiting) {
                break;
            }
        }
        self.observe_queue(|o, repo| o.yielded(repo, branch, start.elapsed()));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use object_store::memory::InMemory;

    use super::*;

    fn store() -> Store {
        Store::new(Arc::new(InMemory::new()), "")
    }

    /// While its batch keeps trying, a request is always there, never looks
    /// stale to another publisher, and is gone afterwards.
    #[tokio::test(start_paused = true)]
    async fn a_request_stays_fresh_until_it_is_dropped() {
        let store = store();
        let observer = Turns::default();
        let request = Request::new(store.clone(), &new_id(), "main");
        let mut keys = HashSet::new();
        for _ in 0..300 {
            tokio::time::sleep(Duration::from_millis(50)).await; // 15 s in all
            let now = store.list(&prefix("main")).await.unwrap();
            assert!((1..=2).contains(&now.len()), "{now:?}");
            keys.extend(now.clone());
            let (waiting, dead) = observer.observe("main", now);
            assert_eq!((waiting.len(), dead.len()), (1, 0));
        }
        assert!(keys.len() >= 9, "renewed: {}", keys.len());
        drop(request);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(store.list(&prefix("main")).await.unwrap(), [""; 0]);
    }

    /// A crashed publisher's request counts for 2 s, and is cleaned up after
    /// 10. One's own never counts, and neither does another branch's.
    #[tokio::test(start_paused = true)]
    async fn a_request_with_no_one_behind_it_expires() {
        let observer = Turns::default();
        let crashed = format!("{}/{}-{}", prefix("main"), new_id(), new_id());
        let own = format!("{}/{}-{}", prefix("main"), observer.publisher, new_id());
        let keys = || vec![crashed.clone(), own.clone()];
        for (at, want) in [
            (0, (true, vec![])),
            (1999, (true, vec![])),
            (2000, (false, vec![])),
            (9999, (false, vec![])),
            (10_000, (false, vec![crashed.clone()])),
        ] {
            let start = *observer
                .seen()
                .get("main")
                .and_then(|m| m.values().next())
                .unwrap_or(&Instant::now());
            tokio::time::sleep_until(start + Duration::from_millis(at)).await;
            let (waiting, dead) = observer.observe("main", keys());
            assert_eq!((!waiting.is_empty(), dead), want, "at {at} ms");
        }
        assert_eq!(observer.observe("main", vec![own]), Default::default());
        assert!(observer.seen().is_empty(), "nothing is remembered");
        assert_ne!(prefix("main"), prefix("dev"));
    }
}
