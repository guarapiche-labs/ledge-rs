//! Many merges into one branch (#135, design 0019): the targets the merge
//! queue must reach, measured on a store with S3-like latency.
//!
//! The target tests are `#[ignore]` until the queue lands (design 0019,
//! "Implementation plan", PR 3). Run them to see today's numbers:
//!
//! ```sh
//! cargo test --release -p ledge-rs-core --test merge_queue -- --ignored --nocapture
//! ```

mod slow_store;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ledge_rs_core::{MergeOptions, RepoOptions, Repository, Result, TreeConfig};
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
#[ignore = "design 0019's target; passes once the merge queue lands (#135)"]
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
#[ignore = "design 0019's target; passes once the merge queue lands (#135)"]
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
#[ignore = "design 0019's target; passes once the merge queue lands (#135)"]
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
