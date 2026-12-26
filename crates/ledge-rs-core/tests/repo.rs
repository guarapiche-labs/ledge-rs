//! Repository behavior: branches, staging, commit, diff, merge.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_core::{
    Error, MergeOptions, MergeStrategy, RepoOptions, Repository, ResetScope, Store, TreeConfig,
};
use object_store::memory::InMemory;

const SMALL: TreeConfig = TreeConfig {
    leaf_target: 8,
    inner_target: 4,
};

async fn repo() -> Repository {
    let r = Repository::create(
        Arc::new(InMemory::new()),
        "repos/test",
        "main",
        SMALL,
        RepoOptions::default(),
    )
    .await
    .unwrap();
    // Tests write to main directly; protection has its own tests.
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

fn b(s: &str) -> Bytes {
    Bytes::from(s.to_owned())
}

async fn read(r: &Repository, reference: &str, path: &str) -> Option<String> {
    r.get(reference, path)
        .await
        .unwrap()
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
}

#[tokio::test]
async fn create_open_and_reject_duplicate() {
    let store: Arc<InMemory> = Arc::new(InMemory::new());
    Repository::create(store.clone(), "r", "main", SMALL, RepoOptions::default())
        .await
        .unwrap();
    let err = Repository::create(store.clone(), "r", "main", SMALL, RepoOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::AlreadyExists(_)));
    let r = Repository::open(store, "r", RepoOptions::default())
        .await
        .unwrap();
    assert_eq!(r.branches().await.unwrap(), vec!["main"]);
    assert_eq!(r.log("main", 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn staged_writes_are_visible_on_the_branch_only() {
    let r = repo().await;
    r.put("main", "a.txt", b("1")).await.unwrap();
    assert_eq!(read(&r, "main", "a.txt").await.as_deref(), Some("1"));
    // Not committed: the head commit does not have it.
    let head = r.resolve("main").await.unwrap().to_string();
    assert_eq!(read(&r, &head, "a.txt").await, None);
    // Branches only see committed state of their source.
    r.create_branch("dev", "main").await.unwrap();
    assert_eq!(read(&r, "dev", "a.txt").await, None);
    assert_eq!(r.uncommitted("main").await.unwrap().len(), 1);
}

#[tokio::test]
async fn commit_then_branch_isolation() {
    let r = repo().await;
    r.put("main", "a.txt", b("1")).await.unwrap();
    let c1 = r.commit("main", "first", BTreeMap::new()).await.unwrap();
    assert_eq!(r.uncommitted("main").await.unwrap(), vec![]);
    assert_eq!(
        read(&r, &c1.to_string(), "a.txt").await.as_deref(),
        Some("1")
    );

    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "a.txt", b("2")).await.unwrap();
    r.delete("dev", "missing-is-fine.txt").await.unwrap();
    r.commit("dev", "change", BTreeMap::new()).await.unwrap();
    assert_eq!(read(&r, "main", "a.txt").await.as_deref(), Some("1"));
    assert_eq!(read(&r, "dev", "a.txt").await.as_deref(), Some("2"));

    let d = r.diff("main", "dev").await.unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].path, "a.txt");

    let err = r
        .commit("main", "nothing", BTreeMap::new())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NoChanges(_)));
}

#[tokio::test]
async fn list_merges_staged_and_committed() {
    let r = repo().await;
    for i in 0..30 {
        r.put("main", &format!("t/p{i:02}"), b("x")).await.unwrap();
    }
    r.commit("main", "c", BTreeMap::new()).await.unwrap();
    r.delete("main", "t/p05").await.unwrap();
    r.put("main", "t/p99", b("y")).await.unwrap();
    r.put("main", "u/other", b("z")).await.unwrap();
    let names: Vec<_> = r
        .list("main", "t/")
        .await
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(names.len(), 30);
    assert!(!names.contains(&"t/p05".to_string()));
    assert!(names.contains(&"t/p99".to_string()));
}

/// Milestone 1: a successful run appears on main only after the merge, as one commit.
#[tokio::test]
async fn run_branch_merge_is_one_commit_on_main() {
    let r = repo().await;
    r.put("main", "existing", b("0")).await.unwrap();
    r.commit("main", "seed", BTreeMap::new()).await.unwrap();

    r.create_branch("run-1", "main").await.unwrap();
    r.put("run-1", "out/a.parquet", b("a")).await.unwrap();
    r.put("run-1", "out/b.parquet", b("b")).await.unwrap();
    r.commit("run-1", "outputs", BTreeMap::new()).await.unwrap();
    assert_eq!(read(&r, "main", "out/a.parquet").await, None);

    let before = r.log("main", 100).await.unwrap().len();
    let m = r
        .merge("run-1", "main", &MergeOptions::default())
        .await
        .unwrap();
    let log = r.log("main", 100).await.unwrap();
    assert_eq!(log.len(), before + 1);
    assert_eq!(log[0].0, m);
    assert_eq!(log[0].1.parents.len(), 2);
    assert_eq!(
        read(&r, "main", "out/b.parquet").await.as_deref(),
        Some("b")
    );

    let err = r
        .merge("run-1", "main", &MergeOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NothingToMerge(_)));
}

/// Milestone 1: concurrent runs do not interfere; a conflicting merge is reported.
#[tokio::test]
async fn conflicts_are_reported_not_overwritten() {
    let r = repo().await;
    r.put("main", "shared", b("base")).await.unwrap();
    r.put("main", "del-vs-change", b("base")).await.unwrap();
    r.commit("main", "seed", BTreeMap::new()).await.unwrap();
    r.create_branch("a", "main").await.unwrap();
    r.create_branch("b", "main").await.unwrap();

    r.put("a", "shared", b("from-a")).await.unwrap();
    r.put("a", "only-a", b("a")).await.unwrap();
    r.put("a", "same-both", b("same")).await.unwrap();
    r.delete("a", "del-vs-change").await.unwrap();
    r.commit("a", "a", BTreeMap::new()).await.unwrap();

    r.put("b", "shared", b("from-b")).await.unwrap();
    r.put("b", "same-both", b("same")).await.unwrap();
    r.put("b", "del-vs-change", b("changed")).await.unwrap();
    r.commit("b", "b", BTreeMap::new()).await.unwrap();

    r.merge("a", "main", &MergeOptions::default())
        .await
        .unwrap();
    let main_before = r.resolve("main").await.unwrap();
    match r
        .merge("b", "main", &MergeOptions::default())
        .await
        .unwrap_err()
    {
        Error::Conflict(paths) => assert_eq!(paths, vec!["del-vs-change", "shared"]),
        e => panic!("expected conflict, got {e}"),
    }
    assert_eq!(
        r.resolve("main").await.unwrap(),
        main_before,
        "main unchanged on conflict"
    );

    let dest_wins = MergeOptions {
        strategy: MergeStrategy::DestWins,
        ..MergeOptions::default()
    };
    r.create_branch("check-dest", "main").await.unwrap();
    r.merge("b", "check-dest", &dest_wins).await.unwrap();
    assert_eq!(
        read(&r, "check-dest", "shared").await.as_deref(),
        Some("from-a")
    );
    assert_eq!(read(&r, "check-dest", "del-vs-change").await, None);

    let source_wins = MergeOptions {
        strategy: MergeStrategy::SourceWins,
        ..MergeOptions::default()
    };
    r.merge("b", "main", &source_wins).await.unwrap();
    assert_eq!(read(&r, "main", "shared").await.as_deref(), Some("from-b"));
    assert_eq!(
        read(&r, "main", "del-vs-change").await.as_deref(),
        Some("changed")
    );
    assert_eq!(read(&r, "main", "only-a").await.as_deref(), Some("a"));
    assert_eq!(read(&r, "main", "same-both").await.as_deref(), Some("same"));
}

#[tokio::test]
async fn merge_into_dirty_branch_is_refused() {
    let r = repo().await;
    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "x", b("1")).await.unwrap();
    r.commit("dev", "x", BTreeMap::new()).await.unwrap();
    r.put("main", "uncommitted", b("1")).await.unwrap();
    let err = r
        .merge("dev", "main", &MergeOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::DestinationDirty { .. }));
}

/// #395: a write that changes nothing stayed staged, didn't count, and then
/// hid the version that a merge brought in.
#[tokio::test]
async fn an_uncommitted_file_that_changes_nothing_still_makes_a_branch_dirty() {
    let r = repo().await;
    r.put("main", "f", b("v1")).await.unwrap();
    r.commit("main", "v1", BTreeMap::new()).await.unwrap();
    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "f", b("v2")).await.unwrap();
    r.put("dev", "new", b("n")).await.unwrap();
    r.commit("dev", "v2", BTreeMap::new()).await.unwrap();
    let head = r.resolve("main").await.unwrap();

    r.put("main", "f", b("v1")).await.unwrap(); // the same content
    r.delete("main", "new").await.unwrap(); // not there
    let status: Vec<String> = r
        .uncommitted("main")
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.path)
        .collect();
    assert_eq!(status, ["f", "new"]);

    let refused = |e: Error| match e {
        Error::DestinationDirty { branch, paths } => {
            assert_eq!((branch.as_str(), paths), ("main", status.clone()));
        }
        e => panic!("{e:?}"),
    };
    let opts = MergeOptions::default();
    refused(r.merge("dev", "main", &opts).await.unwrap_err());
    refused(r.revert("main", "main", None).await.unwrap_err());
    let e = r.upload(b("v3")).await.unwrap();
    let batch = BTreeMap::from([("other".to_string(), Some(e))]);
    let res = r
        .commit_changes("main", batch.clone(), "b", BTreeMap::new())
        .await;
    refused(res.unwrap_err());
    assert_eq!(r.resolve("main").await.unwrap(), head, "nothing moved");

    // Writing it again is fine, and `commit` clears what changes nothing.
    r.put("main", "f", b("v1")).await.unwrap();
    let e = r.commit("main", "none", BTreeMap::new()).await.unwrap_err();
    assert!(matches!(e, Error::NoChanges(_)), "{e:?}");
    assert_eq!(r.uncommitted("main").await.unwrap(), vec![]);
    r.commit_changes("main", batch, "b", BTreeMap::new())
        .await
        .unwrap();

    // So does `reset`, and then the merge's version is the one read.
    r.put("main", "f", b("v1")).await.unwrap();
    r.reset("main", ResetScope::Path("f".into())).await.unwrap();
    r.merge("dev", "main", &opts).await.unwrap();
    assert_eq!(read(&r, "main", "f").await.as_deref(), Some("v2"));
    assert_eq!(read(&r, "main", "new").await.as_deref(), Some("n"));
}

/// However much is staged, a refusal names, and reads, at most 100 paths.
#[tokio::test]
async fn a_refusal_names_at_most_a_hundred_files() {
    let r = repo().await;
    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "x", b("1")).await.unwrap();
    r.commit("dev", "x", BTreeMap::new()).await.unwrap();
    for i in 0..130 {
        r.put("main", &format!("f{i:03}"), b("1")).await.unwrap();
    }
    let before = r.store().stats();
    let e = r
        .merge("dev", "main", &MergeOptions::default())
        .await
        .unwrap_err();
    let gets = (r.store().stats() - before).gets;
    let Error::DestinationDirty { paths, .. } = &e else {
        panic!("{e:?}");
    };
    assert_eq!(paths.len(), 100);
    assert!(paths.is_sorted());
    assert!(gets < 115, "{gets} reads");
    assert!(e.to_string().len() < 200, "{e}");
}

#[tokio::test]
async fn merge_base_criss_cross_and_tags() {
    let r = repo().await;
    r.create_branch("x", "main").await.unwrap();
    r.put("main", "m1", b("1")).await.unwrap();
    r.commit("main", "m1", BTreeMap::new()).await.unwrap();
    r.put("x", "x1", b("1")).await.unwrap();
    r.commit("x", "x1", BTreeMap::new()).await.unwrap();
    // merge both ways (criss-cross)
    r.merge("x", "main", &MergeOptions::default())
        .await
        .unwrap();
    r.create_tag("v1", "main").await.unwrap();
    r.put("x", "x2", b("2")).await.unwrap();
    r.commit("x", "x2", BTreeMap::new()).await.unwrap();
    r.merge("x", "main", &MergeOptions::default())
        .await
        .unwrap();
    assert_eq!(read(&r, "main", "x2").await.as_deref(), Some("2"));
    assert_eq!(read(&r, "v1", "x2").await, None);
    assert_eq!(read(&r, "v1", "x1").await.as_deref(), Some("1"));
    assert!(matches!(
        r.create_tag("v1", "main").await.unwrap_err(),
        Error::AlreadyExists(_)
    ));
}

#[tokio::test]
async fn names_and_paths_are_validated() {
    let r = repo().await;
    for bad in ["", "-x", ".x", "a/b", "a b"] {
        assert!(
            matches!(
                r.create_branch(bad, "main").await.unwrap_err(),
                Error::Invalid { .. }
            ),
            "{bad:?}"
        );
    }
    for bad in ["", "/abs"] {
        assert!(
            matches!(
                r.put("main", bad, b("1")).await.unwrap_err(),
                Error::Invalid { .. }
            ),
            "{bad:?}"
        );
    }
    assert!(matches!(
        r.delete_branch("main").await.unwrap_err(),
        Error::Invalid { .. }
    ));
}

/// The core safety property of the staging protocol: no acknowledged write is
/// lost, even when commits race with writers. Writers and committers run
/// concurrently over a store with random latency (so interleavings vary);
/// afterwards every acknowledged path must be committed or still staged.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn no_acknowledged_write_is_lost_under_concurrent_commits() {
    let lost = staging_race(false, 3).await;
    assert_eq!(
        lost, 0,
        "validated protocol lost {lost} acknowledged writes"
    );
}

/// Runs the race; returns the number of acknowledged-but-lost writes.
async fn staging_race(skip_validation: bool, seed: u64) -> usize {
    let store = Store::new(Arc::new(InMemory::new()), format!("race-{seed}"))
        .with_latency(Duration::from_micros(50), Duration::from_millis(3));
    let opts = RepoOptions {
        unsafe_skip_write_validation: skip_validation,
        ..RepoOptions::default()
    };
    let r = Repository::create_on(store, "main", SMALL, opts)
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    let writers = 16;
    let per_writer = 40;
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let committer = {
        let (r, done) = (r.clone(), done.clone());
        tokio::spawn(async move {
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                match r.commit("main", "periodic", BTreeMap::new()).await {
                    Ok(_) | Err(Error::NoChanges(_) | Error::ConcurrentUpdate(_)) => {}
                    Err(e) => panic!("commit failed: {e}"),
                }
            }
        })
    };
    let mut handles = Vec::new();
    for w in 0..writers {
        let r = r.clone();
        handles.push(tokio::spawn(async move {
            let mut acked = Vec::new();
            for i in 0..per_writer {
                let path = format!("w{w:02}/f{i:03}");
                r.put("main", &path, Bytes::from(path.clone()))
                    .await
                    .unwrap();
                acked.push(path);
            }
            acked
        }));
    }
    let mut acked = Vec::new();
    for h in handles {
        acked.extend(h.await.unwrap());
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    committer.await.unwrap();
    // Final commit of whatever is still staged.
    let _ = r.commit("main", "final", BTreeMap::new()).await;

    let present: std::collections::HashSet<String> = r
        .list("main", "")
        .await
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    acked.iter().filter(|p| !present.contains(*p)).count()
}

#[tokio::test]
async fn commit_changes_is_atomic_and_leaves_nothing_staged() {
    let r = repo().await;
    let mut changes = BTreeMap::new();
    for i in 0..50 {
        changes.insert(
            format!("run/out{i:02}"),
            Some(r.upload(b("x")).await.unwrap()),
        );
    }
    let before = r.log("main", 100).await.unwrap().len();
    r.commit_changes("main", changes, "run outputs", BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(r.log("main", 100).await.unwrap().len(), before + 1);
    let head = r.resolve("main").await.unwrap().to_string();
    assert_eq!(r.list(&head, "run/").await.unwrap().len(), 50);
    assert_eq!(r.uncommitted("main").await.unwrap(), vec![]);
}
