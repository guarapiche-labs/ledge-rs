//! Many merges into one branch (#135, design 0019): the targets the merge
//! queue must reach, measured on a store with S3-like latency.
//!
//! The burst tests run in CI. The sustained one takes 20 s, so it runs by
//! hand; `--nocapture` prints every test's latencies:
//!
//! ```sh
//! cargo test --release -p ledge-rs-core --test merge_queue -- --include-ignored --nocapture
//! ```

mod slow_store;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ledge_rs_core::{MergeOptions, QueueObserver, RepoOptions, Repository, Result, TreeConfig};
use object_store::ObjectStoreExt;
use object_store::path::Path;
use slow_store::{Latency, SlowStore};
use tokio::sync::Barrier;

/// Design 0019's target: p99 of a 50-merge burst on S3 (#264, question 4).
const P99_TARGET: Duration = Duration::from_secs(2);

/// A repository on a fresh slow store, and `n` run branches, each with one
/// committed file of its own (no conflicts). Latency is off during setup and
/// on when this returns.
async fn runs(n: usize) -> (Arc<SlowStore>, Repository) {
    let store = SlowStore::new(Latency::S3);
    store.set_latency(false);
    let r = Repository::create(
        store.clone(),
        "repo",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    futures::future::try_join_all((0..n).map(|i| {
        let r = r.clone();
        async move {
            let b = run_branch(i);
            r.create_branch(&b, "main").await?;
            r.put(
                &b,
                &format!("runs/{i}.csv"),
                Bytes::from(format!("run {i}\n")),
            )
            .await?;
            r.commit(&b, &format!("run {i}"), BTreeMap::new()).await?;
            Ok::<_, ledge_rs_core::Error>(())
        }
    }))
    .await
    .unwrap();
    store.set_latency(true);
    (store, r)
}

fn run_branch(i: usize) -> String {
    format!("run-{i}")
}

/// Merge run `i` into `main` as its own author and message, the way a
/// pipeline run does. Returns the merge's latency.
async fn merge_run(r: &Repository, i: usize) -> (Duration, Result<ledge_rs_core::CommitId>) {
    let r = r.with_identity("runner", Some(format!("author-{i}")));
    let opts = MergeOptions {
        message: format!("merge run {i}"),
        ..MergeOptions::default()
    };
    let t = Instant::now();
    let res = r.merge(&run_branch(i), "main", &opts).await;
    (t.elapsed(), res)
}

/// Latency percentiles (nearest rank) and failures, printed for the record.
struct Report {
    p50: Duration,
    p99: Duration,
    failed: Vec<String>,
}

fn report(name: &str, results: &[(Duration, Result<ledge_rs_core::CommitId>)]) -> Report {
    let mut lat: Vec<Duration> = results.iter().map(|(d, _)| *d).collect();
    lat.sort();
    // Nearest rank: the smallest value with at least `percent`% at or below it.
    let rank = |percent: usize| lat[(percent * lat.len()).div_ceil(100).clamp(1, lat.len()) - 1];
    let failed: Vec<String> = results
        .iter()
        .filter_map(|(_, r)| r.as_ref().err().map(ToString::to_string))
        .collect();
    let rep = Report {
        p50: rank(50),
        p99: rank(99),
        failed,
    };
    eprintln!(
        "{name}: {} merges, p50 {:?}, p99 {:?}, max {:?}, {} failed {:?}",
        lat.len(),
        rep.p50,
        rep.p99,
        lat.last().unwrap(),
        rep.failed.len(),
        rep.failed.iter().collect::<BTreeSet<_>>(),
    );
    rep
}

/// `main`'s newest `n` commits are `n` merge commits, one per run, each with
/// its own message and author, on a first-parent chain.
async fn one_commit_per_merge(r: &Repository, n: usize) {
    let log = r.log("main", n + 1).await.unwrap();
    let merges = &log[..n];
    assert!(
        merges.iter().all(|(_, c)| c.parents.len() == 2),
        "the newest {n} commits on main are merges"
    );
    let got: BTreeSet<(String, Option<String>)> = merges
        .iter()
        .map(|(_, c)| (c.message.clone(), c.author.clone()))
        .collect();
    let want: BTreeSet<(String, Option<String>)> = (0..n)
        .map(|i| (format!("merge run {i}"), Some(format!("author-{i}"))))
        .collect();
    assert_eq!(
        got, want,
        "one commit per merge, with its own message and author"
    );
    let files = r.list("main", "runs/").await.unwrap();
    assert_eq!(files.len(), n, "every run's file is on main");
}

/// 50 runs finish together and merge into `main` at once (#264, question 4):
/// all succeed, p99 under 2 s, one commit each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn burst_of_50_merges_into_one_branch() {
    const N: usize = 50;
    let (_store, r) = runs(N).await;
    let start = Arc::new(Barrier::new(N));
    let tasks: Vec<_> = (0..N)
        .map(|i| {
            let (r, start) = (r.clone(), start.clone());
            tokio::spawn(async move {
                start.wait().await;
                merge_run(&r, i).await
            })
        })
        .collect();
    let results = futures::future::try_join_all(tasks).await.unwrap();
    let rep = report("burst", &results);
    assert!(rep.failed.is_empty(), "no merge fails: {:?}", rep.failed);
    assert!(
        rep.p99 < P99_TARGET,
        "p99 {:?} under {P99_TARGET:?}",
        rep.p99
    );
    one_commit_per_merge(&r, N).await;
}

/// Merges arriving at 50/s for 20 s (#264, question 4): none fails, and
/// latency stays bounded (p99 under 2 s).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "20 s; run by hand (see the module docs)"]
async fn sustained_50_merges_per_second() {
    const RATE: u32 = 50;
    const N: usize = 1000; // 20 s
    let (_store, r) = runs(N).await;
    let t0 = tokio::time::Instant::now();
    let tasks: Vec<_> = (0..N)
        .map(|i| {
            let r = r.clone();
            let at = t0 + Duration::from_secs(1) * u32::try_from(i).unwrap() / RATE;
            tokio::spawn(async move {
                tokio::time::sleep_until(at).await;
                merge_run(&r, i).await
            })
        })
        .collect();
    let results = futures::future::try_join_all(tasks).await.unwrap();
    let rep = report("sustained", &results);
    assert!(rep.failed.is_empty(), "no merge fails: {:?}", rep.failed);
    assert!(
        rep.p99 < P99_TARGET,
        "p99 {:?} under {P99_TARGET:?}",
        rep.p99
    );
    one_commit_per_merge(&r, N).await;
}

/// Two processes (two separately opened handles, so two queues) share one
/// branch: a 50-merge burst split between them all succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn burst_split_across_two_replicas() {
    const N: usize = 50;
    let (store, r) = runs(N).await;
    let replicas = [
        Repository::open(store.clone(), "repo", RepoOptions::default())
            .await
            .unwrap(),
        Repository::open(store.clone(), "repo", RepoOptions::default())
            .await
            .unwrap(),
    ];
    let start = Arc::new(Barrier::new(N));
    let tasks: Vec<_> = (0..N)
        .map(|i| {
            let (r, start) = (replicas[i % 2].clone(), start.clone());
            tokio::spawn(async move {
                start.wait().await;
                merge_run(&r, i).await
            })
        })
        .collect();
    let results = futures::future::try_join_all(tasks).await.unwrap();
    let rep = report("two replicas", &results);
    assert!(rep.failed.is_empty(), "no merge fails: {:?}", rep.failed);
    assert!(
        rep.p99 < P99_TARGET,
        "p99 {:?} under {P99_TARGET:?}",
        rep.p99
    );
    one_commit_per_merge(&r, N).await;
}

// ---- the slow store itself ---------------------------------------------------

#[tokio::test]
async fn slow_store_delays_requests() {
    let store = SlowStore::new(Latency::S3);
    let p = Path::from("a");
    let t = Instant::now();
    store
        .put(&p, Bytes::from_static(b"x").into())
        .await
        .unwrap();
    assert!(
        t.elapsed() >= Latency::S3.write,
        "a put waits the write latency"
    );
    let t = Instant::now();
    store.get(&p).await.unwrap();
    assert!(
        t.elapsed() >= Latency::S3.read,
        "a get waits the read latency"
    );

    store.set_latency(false);
    let t = Instant::now();
    store.get(&p).await.unwrap();
    assert!(
        t.elapsed() < Latency::S3.read,
        "no latency when switched off"
    );
}

#[tokio::test]
async fn slow_store_ambiguous_put_is_applied_but_fails() {
    let store = SlowStore::new(Latency::S3);
    store.set_latency(false);
    store.ambiguous_put("refs/");
    let p = Path::from("refs/main");
    assert!(
        store
            .put(&p, Bytes::from_static(b"1").into())
            .await
            .is_err(),
        "the caller sees a failure"
    );
    let got = store.get(&p).await.unwrap().bytes().await.unwrap();
    assert_eq!(&got[..], b"1", "but the put was applied");
    store
        .put(&p, Bytes::from_static(b"2").into())
        .await
        .expect("only the next matching put is ambiguous");
}

// ---- fair turns between processes (design 0025, #368) ------------------------

/// What a queue reports about turns.
#[derive(Debug, Default)]
struct TurnCounts {
    requested: AtomicUsize,
    yielded: AtomicUsize,
}

impl QueueObserver for TurnCounts {
    fn turn_requested(&self, _repo: &str, _branch: &str) {
        self.requested.fetch_add(1, Ordering::Relaxed);
    }
    fn yielded(&self, _repo: &str, _branch: &str, wait: Duration) {
        assert!(wait < Duration::from_millis(2200), "{wait:?}");
        self.yielded.fetch_add(1, Ordering::Relaxed);
    }
}

/// `handles` processes with 16 workers each merge into `main` without a
/// pause for `time`. Returns each one's merge latencies.
async fn race(handles: usize, time: Duration) -> (Vec<Vec<Duration>>, Arc<TurnCounts>) {
    let (store, _) = runs(0).await;
    let counts = Arc::new(TurnCounts::default());
    let end = tokio::time::Instant::now() + time;
    let mut tasks = Vec::new();
    for h in 0..handles {
        let opts = RepoOptions {
            queue_observer: Some(counts.clone()),
            ..RepoOptions::default()
        };
        let r = Repository::open(store.clone(), "repo", opts).await.unwrap();
        for w in 0..16 {
            let r = r.clone();
            tasks.push(tokio::spawn(async move {
                let mut took = Vec::new();
                for n in 0.. {
                    if tokio::time::Instant::now() >= end {
                        break;
                    }
                    let b = format!("h{h}-w{w}-{n}");
                    r.create_branch(&b, "main").await.unwrap();
                    r.put(&b, &b, Bytes::from_static(b"x")).await.unwrap();
                    r.commit(&b, &b, BTreeMap::new()).await.unwrap();
                    let t = tokio::time::Instant::now();
                    r.merge(&b, "main", &MergeOptions::default()).await.unwrap();
                    took.push(t.elapsed());
                }
                (h, took)
            }));
        }
    }
    let mut took = vec![Vec::new(); handles];
    for t in tasks {
        let (h, mut t) = t.await.unwrap();
        took[h].append(&mut t);
    }
    (took, counts)
}

/// Processes that merge into one branch without a server in between used to
/// starve each other: one got nearly every merge, and another's took 11 s.
/// The clock is simulated, so 20 s of merging take a moment.
#[tokio::test(start_paused = true)]
async fn racing_processes_get_equal_shares() {
    for handles in [2, 3] {
        let (took, counts) = race(handles, Duration::from_secs(20)).await;
        let merges: Vec<usize> = took.iter().map(Vec::len).collect();
        let p99: Vec<Duration> = took
            .iter()
            .map(|t| {
                let mut t = t.clone();
                t.sort();
                t[(t.len() * 99).div_ceil(100) - 1]
            })
            .collect();
        eprintln!("{handles} handles: merges {merges:?}, p99 {p99:?}, {counts:?}");
        let fair = merges.iter().sum::<usize>() / handles;
        assert!(merges.iter().all(|m| *m * 2 > fair), "{merges:?}");
        // About 2.9 s and 5.2 s; without turns, the loser's took over 20 s.
        let limit = Duration::from_millis(2500) * u32::try_from(handles).unwrap();
        assert!(p99.iter().all(|p| *p < limit), "{p99:?}");
        assert!(counts.yielded.load(Ordering::Relaxed) > 0, "{counts:?}");
    }
}

/// One process alone never asks, never waits, and leaves nothing behind.
#[tokio::test(start_paused = true)]
async fn a_single_process_never_asks_for_a_turn() {
    let (took, counts) = race(1, Duration::from_secs(5)).await;
    assert!(took[0].len() > 50, "{}", took[0].len());
    assert_eq!(counts.requested.load(Ordering::Relaxed), 0);
    assert_eq!(counts.yielded.load(Ordering::Relaxed), 0);
}

/// A process that crashed while it waited for a turn holds the others up for
/// at most 2 s, and its request is cleaned up.
#[tokio::test(start_paused = true)]
async fn a_crashed_requester_is_forgotten() {
    const N: usize = 40;
    let (store, _) = runs(N).await;
    store.set_latency(false);
    let counts = Arc::new(TurnCounts::default());
    let opts = RepoOptions {
        queue_observer: Some(counts.clone()),
        ..RepoOptions::default()
    };
    let r = Repository::open(store.clone(), "repo", opts).await.unwrap();
    let hash = blake3::hash(b"main").to_hex();
    let left = Path::from(format!("repo/_ledge/queue/{}/dead-1", &hash[..32]));
    store.put(&left, Bytes::new().into()).await.unwrap();
    let t = tokio::time::Instant::now();
    for i in 0..N {
        merge_run(&r, i).await.1.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // Only the first merge waited: after 2 s the request is stale.
    assert_eq!(counts.yielded.load(Ordering::Relaxed), 1);
    assert!(t.elapsed() < Duration::from_millis(300) * 40 + Duration::from_secs(3));
    assert!(store.get(&left).await.is_err(), "cleaned up after 10 s");
    one_commit_per_merge(&r, N).await;
}
