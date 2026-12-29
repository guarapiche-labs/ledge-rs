//! GC's full scan (design 0027, part 1): it deletes exactly what a plain walk
//! over the public API finds unreferenced, and a linear history isn't read
//! one commit at a time.

mod slow_store;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ledge_rs_core::{
    Cache, CommitId, GcOptions, MergeOptions, MergeStrategy, RepoOptions, Repository, ResetScope,
    Store, TreeConfig,
};
use object_store::memory::InMemory;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use slow_store::{Latency, SlowStore};

/// Small nodes, so a few dozen files make trees of several levels.
const SMALL: TreeConfig = TreeConfig {
    leaf_target: 4,
    inner_target: 3,
};

const DELETE_NOW: GcOptions = GcOptions {
    grace: Duration::ZERO,
    dry_run: false,
};

/// What GC should find, by the plainest means: every commit reachable from
/// every ref and every unexpired tombstone (design 0024), and every file
/// each of them lists.
struct Expected {
    commits: BTreeSet<CommitId>,
    live: BTreeSet<String>,
    /// Unreachable commits, and the addresses they reference.
    orphans: BTreeMap<CommitId, BTreeSet<String>>,
}

async fn addresses(r: &Repository, commit: CommitId) -> BTreeSet<String> {
    r.list(&commit.to_string(), "")
        .await
        .unwrap()
        .into_iter()
        .map(|(_, e)| e.address)
        .collect()
}

fn now_ms() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    i64::try_from(now.as_millis()).unwrap()
}

/// End the recovery window of about half the tombstones.
async fn expire_some(store: &Store, rng: &mut StdRng) {
    for key in store.list("_ledge/gc/retained").await.unwrap() {
        if rng.random_range(0..2u8) == 0 {
            let (bytes, _) = store.get(&key).await.unwrap().unwrap();
            let mut t: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            t["expires_ms"] = 1.into();
            store.put(&key, t.to_string().into()).await.unwrap();
        }
    }
}

async fn expected(r: &Repository, store: &Store) -> Expected {
    let mut live = BTreeSet::new();
    let mut stack: Vec<CommitId> = r.tags().await.unwrap().into_iter().map(|t| t.1).collect();
    for b in r.branches().await.unwrap() {
        stack.push(r.branch_state(&b).await.unwrap().commit);
        for c in r.uncommitted(&b).await.unwrap() {
            live.extend(c.right.map(|e| e.address));
        }
    }
    for t in r.deleted_branches().await.unwrap() {
        if t.expires_ms > now_ms() {
            stack.push(t.commit);
        }
    }
    let mut commits = BTreeSet::new();
    while let Some(id) = stack.pop() {
        if commits.insert(id) {
            live.extend(addresses(r, id).await);
            stack.extend(r.commit_info(id).await.unwrap().parents);
        }
    }
    let retired: BTreeSet<String> = store
        .list("_ledge/gc/retired")
        .await
        .unwrap()
        .into_iter()
        .map(|k| k.rsplit('/').next().unwrap().to_owned())
        .collect();
    let mut orphans = BTreeMap::new();
    for key in store.list("_ledge/commits").await.unwrap() {
        let name = key.rsplit('/').next().unwrap();
        let id: CommitId = name.parse().unwrap();
        if !commits.contains(&id) && !retired.contains(name) {
            orphans.insert(id, addresses(r, id).await);
        }
    }
    Expected {
        commits,
        live,
        orphans,
    }
}

/// One random step of history. Failures (nothing to commit, a conflict) are
/// part of it.
async fn step(r: &Repository, rng: &mut StdRng, n: usize) {
    let branches = r.branches().await.unwrap();
    let b = branches[rng.random_range(0..branches.len())].clone();
    let path = format!(
        "d{}/f{:02}",
        rng.random_range(0..4),
        rng.random_range(0..12)
    );
    match rng.random_range(0..15u8) {
        0..=4 => {
            r.put(&b, &path, Bytes::from(format!("{n}"))).await.unwrap();
        }
        5..=7 => drop(r.commit(&b, "c", BTreeMap::new()).await),
        8 => drop(r.create_branch(&format!("b{n}"), &b).await),
        9 => drop(r.delete_branch(&b).await),
        10 => {
            let opts = MergeOptions {
                strategy: MergeStrategy::SourceWins,
                ..MergeOptions::default()
            };
            drop(r.merge(&b, "main", &opts).await);
        }
        11 => drop(r.create_tag(&format!("t{n}"), &b).await),
        12 => drop(r.reset_hard(&b, &format!("{b}~1")).await),
        13 => {
            if let Some((tag, _)) = r.tags().await.unwrap().first() {
                r.delete_tag(tag).await.unwrap();
            }
        }
        _ => {
            r.delete(&b, &path).await.unwrap();
            if rng.random_range(0..3u8) == 0 {
                r.reset(&b, ResetScope::All).await.unwrap();
            }
        }
    }
}

/// Random histories, with GC runs in between: each run reports and deletes
/// exactly what the plain walk says, and retires exactly the commits that
/// lose data. A third of the histories have no recovery window; in the rest,
/// tombstones keep commits, and some expire before each run.
#[tokio::test]
async fn gc_deletes_exactly_what_a_plain_walk_finds_unreferenced() {
    let (mut deleted, mut retired, mut kept) = (0, 0, 0);
    for seed in 0..30u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let raw = Arc::new(InMemory::new());
        let store = Store::new(raw.clone(), "");
        let r = Repository::create(raw, "", "main", SMALL, RepoOptions::default())
            .await
            .unwrap();
        r.set_protected_branches(vec![]).await.unwrap();
        if seed % 3 == 0 {
            r.set_recovery_window(0).await.unwrap();
        }
        for round in 0..4 {
            for n in 0..40 {
                step(&r, &mut rng, round * 100 + n).await;
            }
            expire_some(&store, &mut rng).await;
            let want = expected(&r, &store).await;
            let data: BTreeSet<String> = store.list("data").await.unwrap().into_iter().collect();
            let doomed: BTreeSet<&String> = data.difference(&want.live).collect();
            let losing = want
                .orphans
                .values()
                .filter(|a| a.iter().any(|x| doomed.contains(x)))
                .count();
            let rep = r.gc(DELETE_NOW).await.unwrap();
            let at = format!("seed {seed}, round {round}: {rep:?}");
            assert_eq!(rep.commits, want.commits.len(), "{at}");
            assert_eq!(rep.live_data, want.live.len(), "{at}");
            assert_eq!(rep.data_deleted, doomed.len(), "{at}");
            assert_eq!(rep.commits_retired, losing, "{at}");
            let left: BTreeSet<String> = store.list("data").await.unwrap().into_iter().collect();
            assert_eq!(left, want.live, "{at}");
            deleted += rep.data_deleted;
            retired += rep.commits_retired;
            let tombstones = r.deleted_branches().await.unwrap();
            assert!(tombstones.iter().all(|t| t.expires_ms > 1), "{at}");
            kept += tombstones.len();
        }
    }
    assert!(
        deleted > 100 && retired > 20 && kept > 100,
        "{deleted} {retired} {kept}"
    );
}

/// A history of 500 commits in one line, on a store with 15 ms reads: one at
/// a time, the commits alone take 7.5 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_linear_history_is_not_read_one_commit_at_a_time() {
    const N: usize = 500;
    let slow = SlowStore::new(Latency::S3);
    slow.set_latency(false);
    let r = Repository::create(slow.clone(), "", "main", SMALL, RepoOptions::default())
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    for i in 0..N {
        r.put("main", &format!("f{i:04}"), Bytes::from("x"))
            .await
            .unwrap();
        r.commit("main", "c", BTreeMap::new()).await.unwrap();
    }
    let cold = RepoOptions {
        cache: Some(Cache::new(0)),
        ..RepoOptions::default()
    };
    let r = Repository::open(slow.clone(), "", cold).await.unwrap();
    slow.set_latency(true);
    let t = Instant::now();
    let rep = r
        .gc(GcOptions {
            dry_run: true,
            ..DELETE_NOW
        })
        .await
        .unwrap();
    let took = t.elapsed();
    eprintln!("gc of {N} commits took {took:?}");
    assert_eq!((rep.commits, rep.live_data), (N + 1, N));
    assert!(took < Duration::from_secs(5), "{took:?}");
}

/// An unreadable commit that nothing reaches doesn't stop a run, as before;
/// one that is reachable does, before anything is deleted.
#[tokio::test]
async fn only_a_reachable_unreadable_commit_stops_a_run() {
    let raw = Arc::new(InMemory::new());
    let store = Store::new(raw.clone(), "");
    let r = Repository::create(raw.clone(), "", "main", SMALL, RepoOptions::default())
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    store
        .put(
            &format!("_ledge/commits/ab/ab{}", "0".repeat(62)),
            "junk".into(),
        )
        .await
        .unwrap();
    r.gc(DELETE_NOW).await.unwrap();

    r.put("main", "f", Bytes::from("1")).await.unwrap();
    r.commit("main", "c1", BTreeMap::new()).await.unwrap();
    let c1 = r.resolve("main").await.unwrap().to_string();
    r.put("main", "f", Bytes::from("2")).await.unwrap();
    r.commit("main", "c2", BTreeMap::new()).await.unwrap();
    r.put("main", "gone", Bytes::from("3")).await.unwrap();
    r.reset("main", ResetScope::All).await.unwrap();
    store
        .put(&format!("_ledge/commits/{}/{c1}", &c1[..2]), "junk".into())
        .await
        .unwrap();
    let fresh = Repository::open(raw, "", RepoOptions::default())
        .await
        .unwrap();
    fresh.gc(DELETE_NOW).await.unwrap_err();
    assert_eq!(
        store.list("data").await.unwrap().len(),
        3,
        "nothing deleted"
    );
}
