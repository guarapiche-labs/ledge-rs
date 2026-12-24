//! How the merge queue publishes batches (design 0019): the same result as
//! merging one at a time, failures that stay with their own merge, limits,
//! an ambiguous compare-and-swap, cancellation, and the audit trail.

mod slow_store;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_core::{
    CommitId, Error, MergeOptions, MergeQueueOptions, MergeStrategy, QueueObserver, QueueRejection,
    RefEvent, RefObserver, RepoOptions, Repository, TreeConfig,
};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use slow_store::{Latency, SlowStore};
use tokio::sync::Barrier;

/// A little latency, so concurrent merges queue up and form batches.
const QUICK: Latency = Latency {
    read: Duration::from_millis(2),
    write: Duration::from_millis(4),
    list: Duration::from_millis(4),
};

async fn repo(latency: Latency, opts: RepoOptions) -> (Arc<SlowStore>, Repository) {
    let store = SlowStore::new(latency);
    store.set_latency(false);
    let r = Repository::create(store.clone(), "repo", "main", TreeConfig::default(), opts)
        .await
        .unwrap();
    (store, r)
}

/// Branch `name` from `main`, with `files` committed on it.
async fn branch(r: &Repository, name: &str, files: &[(String, String)]) {
    r.create_branch(name, "main").await.unwrap();
    for (path, content) in files {
        r.put(name, path, Bytes::from(content.clone()))
            .await
            .unwrap();
    }
    r.commit(name, name, BTreeMap::new()).await.unwrap();
}

/// Merge `branches` into `main` at once, each with its own strategy.
async fn merge_all(
    r: &Repository,
    branches: &[(String, MergeStrategy)],
) -> Vec<Result<CommitId, Error>> {
    let start = Arc::new(Barrier::new(branches.len()));
    let tasks: Vec<_> = branches
        .iter()
        .cloned()
        .map(|(b, strategy)| {
            let (r, start) = (r.clone(), start.clone());
            tokio::spawn(async move {
                start.wait().await;
                let opts = MergeOptions {
                    strategy,
                    message: format!("merge {b}"),
                    ..MergeOptions::default()
                };
                r.merge(&b, "main", &opts).await
            })
        })
        .collect();
    futures::future::join_all(tasks)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect()
}

/// Records the size of every published batch.
#[derive(Debug, Default)]
struct Batches(Mutex<Vec<usize>>);

impl QueueObserver for Batches {
    fn published(&self, _repo: &str, _branch: &str, merges: usize) {
        self.0.lock().unwrap().push(merges);
    }
}

/// The heart of design 0019's "Serializable" invariant: every merge commit
/// a batch published has exactly the tree a lone merge of the same source
/// into the same parent builds, whichever way the batch rebased it. Random
/// overlapping changes, sizes and strategies, across seeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batches_equal_merging_one_at_a_time() {
    let batches = Arc::new(Batches::default());
    for seed in 0..6u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let opts = RepoOptions {
            queue_observer: Some(batches.clone()),
            ..RepoOptions::default()
        };
        let (store, r) = repo(QUICK, opts).await;
        // A base with some files, so changes overlap with existing paths.
        let base: Vec<_> = (0..40)
            .map(|i| (format!("f{i:02}"), format!("base {i}")))
            .collect();
        branch(&r, "seed", &base).await;
        r.merge("seed", "main", &MergeOptions::default())
            .await
            .unwrap();
        let mut branches = Vec::new();
        for i in 0..24 {
            // Small and large merges, so both rebase routes run.
            let n = if rng.random_range(0..4u8) == 0 {
                60
            } else {
                rng.random_range(1..6)
            };
            let files: Vec<_> = (0..n)
                .map(|_| {
                    let k = rng.random_range(0..80u32);
                    (format!("f{k:02}"), format!("run {i} wrote {k}"))
                })
                .collect();
            let name = format!("run-{i}");
            branch(&r, &name, &files).await;
            let strategy = match rng.random_range(0..3u8) {
                0 => MergeStrategy::Fail,
                1 => MergeStrategy::SourceWins,
                _ => MergeStrategy::DestWins,
            };
            branches.push((name, strategy));
        }
        store.set_latency(true);
        let results = merge_all(&r, &branches).await;
        store.set_latency(false);
        for (res, (b, _)) in results.iter().zip(&branches) {
            assert!(
                matches!(res, Ok(_) | Err(Error::Conflict(_))),
                "seed {seed}: {b}: {res:?}"
            );
        }
        let merged: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
        let log = r.log("main", merged.len() + 1).await.unwrap();
        assert_eq!(
            log[..merged.len()]
                .iter()
                .map(|(id, _)| id)
                .collect::<BTreeSet<_>>(),
            merged.iter().copied().collect::<BTreeSet<_>>(),
            "seed {seed}: every successful merge is one commit on main's first-parent chain"
        );
        for (k, (id, c)) in log[..merged.len()].iter().enumerate() {
            let (parent, source) = (c.parents[0], c.parents[1]);
            let strategy = branches
                .iter()
                .find(|(b, _)| c.message == format!("merge {b}"))
                .map(|(_, s)| *s)
                .unwrap();
            let check = format!("check-{seed}-{k}");
            r.create_branch(&check, &parent.to_string()).await.unwrap();
            let opts = MergeOptions {
                strategy,
                ..MergeOptions::default()
            };
            let alone = r.merge(&source.to_string(), &check, &opts).await.unwrap();
            assert_eq!(
                r.commit_info(alone).await.unwrap().tree,
                c.tree,
                "seed {seed}: {id} ({}) differs from merging it alone",
                c.message
            );
        }
    }
    let sizes = batches.0.lock().unwrap().clone();
    let shared = sizes.iter().filter(|&&n| n > 1).count();
    eprintln!("batch sizes: {sizes:?}");
    assert!(
        shared >= 6,
        "merges were batched (so rebases ran): {sizes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflict_fails_only_its_own_merge() {
    let (store, r) = repo(QUICK, RepoOptions::default()).await;
    branch(&r, "seed", &[("x".into(), "0".into())]).await;
    r.merge("seed", "main", &MergeOptions::default())
        .await
        .unwrap();
    branch(&r, "a", &[("x".into(), "a".into())]).await;
    branch(&r, "b", &[("x".into(), "b".into())]).await;
    branch(&r, "c", &[("y".into(), "c".into())]).await;
    store.set_latency(true);
    let fail = MergeStrategy::Fail;
    let res = merge_all(
        &r,
        &[("a".into(), fail), ("b".into(), fail), ("c".into(), fail)],
    )
    .await;
    assert!(res[2].is_ok(), "the unrelated merge lands: {:?}", res[2]);
    let won: Vec<_> = res[..2].iter().filter(|r| r.is_ok()).collect();
    assert_eq!(
        won.len(),
        1,
        "exactly one of the two conflicting merges lands: {res:?}"
    );
    let lost = res[..2].iter().find(|r| r.is_err()).unwrap();
    assert!(
        matches!(lost, Err(Error::Conflict(p)) if p == &["x".to_owned()]),
        "{lost:?}"
    );
    assert_eq!(r.get("main", "y").await.unwrap().unwrap(), Bytes::from("c"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merging_one_source_twice_at_once_lands_once() {
    let (store, r) = repo(QUICK, RepoOptions::default()).await;
    branch(&r, "a", &[("x".into(), "a".into())]).await;
    store.set_latency(true);
    let res = merge_all(
        &r,
        &[
            ("a".into(), MergeStrategy::Fail),
            ("a".into(), MergeStrategy::Fail),
        ],
    )
    .await;
    assert_eq!(res.iter().filter(|r| r.is_ok()).count(), 1, "{res:?}");
    assert!(
        res.iter()
            .any(|r| matches!(r, Err(Error::NothingToMerge(_)))),
        "{res:?}"
    );
    let log = r.log("main", 3).await.unwrap();
    assert_eq!(log.iter().filter(|(_, c)| c.parents.len() == 2).count(), 1);
}

/// Counts the queue's rejections.
#[derive(Debug, Default)]
struct Rejections(Mutex<Vec<QueueRejection>>);

impl QueueObserver for Rejections {
    fn rejected(&self, _repo: &str, _branch: &str, why: QueueRejection) {
        self.0.lock().unwrap().push(why);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_queue_refuses_and_nothing_changes() {
    let seen = Arc::new(Rejections::default());
    let opts = RepoOptions {
        merge_queue: MergeQueueOptions {
            max_waiting: 2,
            ..MergeQueueOptions::default()
        },
        queue_observer: Some(seen.clone()),
        ..RepoOptions::default()
    };
    let (store, r) = repo(Latency::S3, opts).await;
    let names: Vec<_> = (0..12).map(|i| format!("run-{i}")).collect();
    for n in &names {
        branch(&r, n, &[(format!("{n}.csv"), n.clone())]).await;
    }
    store.set_latency(true);
    let res = merge_all(
        &r,
        &names
            .iter()
            .map(|n| (n.clone(), MergeStrategy::Fail))
            .collect::<Vec<_>>(),
    )
    .await;
    store.set_latency(false);
    let refused: Vec<_> = names
        .iter()
        .zip(&res)
        .filter(|(_, r)| matches!(r, Err(Error::ConcurrentUpdate(_))))
        .map(|(n, _)| n)
        .collect();
    assert!(
        !refused.is_empty(),
        "with room for 2, some of 12 are refused: {res:?}"
    );
    assert!(
        res.iter()
            .all(|r| matches!(r, Ok(_) | Err(Error::ConcurrentUpdate(_))))
    );
    for n in &refused {
        assert!(
            r.get("main", &format!("{n}.csv")).await.unwrap().is_none(),
            "{n} changed nothing"
        );
    }
    assert_eq!(seen.0.lock().unwrap().len(), refused.len());
    assert!(
        seen.0
            .lock()
            .unwrap()
            .iter()
            .all(|w| *w == QueueRejection::Full)
    );
    // The queue keeps working.
    r.merge(&refused[0].clone(), "main", &MergeOptions::default())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_that_waits_too_long_fails_and_changes_nothing() {
    let seen = Arc::new(Rejections::default());
    let opts = RepoOptions {
        merge_queue: MergeQueueOptions {
            max_wait: Duration::from_millis(1),
            batch_max_merges: 1,
            ..MergeQueueOptions::default()
        },
        queue_observer: Some(seen.clone()),
        ..RepoOptions::default()
    };
    let (store, r) = repo(Latency::S3, opts).await;
    let names: Vec<_> = (0..6).map(|i| format!("run-{i}")).collect();
    for n in &names {
        branch(&r, n, &[(format!("{n}.csv"), n.clone())]).await;
    }
    store.set_latency(true);
    let res = merge_all(
        &r,
        &names
            .iter()
            .map(|n| (n.clone(), MergeStrategy::Fail))
            .collect::<Vec<_>>(),
    )
    .await;
    store.set_latency(false);
    let expired = res
        .iter()
        .filter(|r| matches!(r, Err(Error::ConcurrentUpdate(_))))
        .count();
    assert!(
        expired > 0,
        "one merge per batch, 1 ms to wait: some expire: {res:?}"
    );
    assert!(
        seen.0
            .lock()
            .unwrap()
            .iter()
            .all(|w| *w == QueueRejection::Deadline)
    );
    for (n, res) in names.iter().zip(&res) {
        let landed = r.get("main", &format!("{n}.csv")).await.unwrap().is_some();
        assert_eq!(landed, res.is_ok(), "{n}: {res:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ambiguous_compare_and_swap_that_landed_is_a_success() {
    let (store, r) = repo(QUICK, RepoOptions::default()).await;
    branch(&r, "a", &[("x".into(), "a".into())]).await;
    // The branch update is applied, but the caller sees an error.
    store.ambiguous_put("_ledge/refs/branches/main");
    let id = r
        .merge("a", "main", &MergeOptions::default())
        .await
        .unwrap();
    assert_eq!(r.resolve("main").await.unwrap(), id);
    let log = r.log("main", 3).await.unwrap();
    assert_eq!(
        log.iter().filter(|(_, c)| c.parents.len() == 2).count(),
        1,
        "published once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_merges_never_break_the_queue() {
    let (store, r) = repo(Latency::S3, RepoOptions::default()).await;
    let names: Vec<_> = (0..16).map(|i| format!("run-{i}")).collect();
    for n in &names {
        branch(&r, n, &[(format!("{n}.csv"), n.clone())]).await;
    }
    store.set_latency(true);
    let tasks: Vec<_> = names
        .iter()
        .map(|n| {
            let (r, n) = (r.clone(), n.clone());
            tokio::spawn(async move { r.merge(&n, "main", &MergeOptions::default()).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(20)).await;
    for t in &tasks[8..] {
        t.abort(); // the request went away while queued
    }
    for t in tasks {
        let _ = t.await;
    }
    // Whatever landed landed once; the queue still publishes.
    let after = r.merge("run-0", "main", &MergeOptions::default()).await;
    assert!(matches!(after, Err(Error::NothingToMerge(_))), "{after:?}");
    branch(&r, "late", &[("late.csv".into(), "late".into())]).await;
    r.merge("late", "main", &MergeOptions::default())
        .await
        .unwrap();
    let log = r.log("main", 40).await.unwrap();
    let merges: Vec<_> = log.iter().filter(|(_, c)| c.parents.len() == 2).collect();
    let sources: BTreeSet<_> = merges.iter().map(|(_, c)| c.parents[1]).collect();
    assert_eq!(sources.len(), merges.len(), "no source merged twice");
}

/// One `merge` audit event: before, after, author.
type MergeEvent = (Option<CommitId>, Option<CommitId>, Option<String>);

/// Records the audit events.
#[derive(Debug, Default)]
struct Events(Mutex<Vec<MergeEvent>>);

impl RefObserver for Events {
    fn ref_moved(&self, e: &RefEvent) {
        if e.op == "merge" {
            self.0
                .lock()
                .unwrap()
                .push((e.before, e.after, e.author.clone()));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_merge_has_its_own_audit_event_chained_along_history() {
    let events = Arc::new(Events::default());
    let opts = RepoOptions {
        observer: Some(events.clone()),
        ..RepoOptions::default()
    };
    let (store, r) = repo(QUICK, opts).await;
    let names: Vec<_> = (0..20).map(|i| format!("run-{i}")).collect();
    for n in &names {
        branch(&r, n, &[(format!("{n}.csv"), n.clone())]).await;
    }
    store.set_latency(true);
    let start = Arc::new(Barrier::new(names.len()));
    let tasks: Vec<_> = names
        .iter()
        .map(|n| {
            let (r, n, start) = (
                r.with_identity("runner", Some(format!("author-{n}"))),
                n.clone(),
                start.clone(),
            );
            tokio::spawn(async move {
                start.wait().await;
                r.merge(&n, "main", &MergeOptions::default()).await.unwrap()
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap();
    }
    let ev = events.0.lock().unwrap().clone();
    assert_eq!(ev.len(), names.len(), "one event per merge");
    // Events follow the first-parent chain: each `before` is the previous `after`.
    let log = r.log("main", names.len() + 1).await.unwrap();
    let chain: Vec<CommitId> = log.iter().rev().map(|(id, _)| *id).collect();
    for w in chain.windows(2) {
        assert!(
            ev.iter()
                .any(|(b, a, _)| *b == Some(w[0]) && *a == Some(w[1])),
            "an event moves main from {} to {}",
            w[0],
            w[1]
        );
    }
    let authors: BTreeSet<_> = ev.iter().filter_map(|(_, _, a)| a.clone()).collect();
    assert_eq!(
        authors.len(),
        names.len(),
        "each event carries its own caller"
    );
}

/// A batch must not rely on the shared cache for its own unstored commits:
/// the cache is bounded and may refuse or evict any entry (the load test
/// hit this through ledge-server). With a cache that keeps nothing, every
/// batched merge still lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batches_do_not_depend_on_the_cache() {
    let opts = RepoOptions {
        cache: Some(ledge_rs_core::Cache::new(0)),
        queue_observer: Some(Arc::new(Batches::default())),
        ..RepoOptions::default()
    };
    let (store, r) = repo(QUICK, opts).await;
    let names: Vec<_> = (0..24).map(|i| format!("run-{i}")).collect();
    for n in &names {
        branch(&r, n, &[(format!("{n}.csv"), n.clone())]).await;
    }
    store.set_latency(true);
    let res = merge_all(
        &r,
        &names
            .iter()
            .map(|n| (n.clone(), MergeStrategy::Fail))
            .collect::<Vec<_>>(),
    )
    .await;
    assert!(res.iter().all(Result::is_ok), "{res:?}");
}
