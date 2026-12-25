//! Batch commits state the head they are based on (design 0017, #266), so
//! concurrent writers can't silently overwrite each other's paths.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ledge_rs_core::{
    Catalog, CommitId, Entry, Error, ExpectedHead, RefEvent, RefObserver, RepoOptions, Repository,
    TreeConfig,
};
use object_store::memory::InMemory;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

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
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

async fn up(r: &Repository, s: &str) -> Entry {
    r.upload(Bytes::from(s.to_owned())).await.unwrap()
}

/// `path -> Some(entry)` for each `(path, content)`.
async fn puts(r: &Repository, files: &[(&str, &str)]) -> BTreeMap<String, Option<Entry>> {
    let mut out = BTreeMap::new();
    for (p, s) in files {
        out.insert((*p).to_owned(), Some(up(r, s).await));
    }
    out
}

async fn commit(
    r: &Repository,
    changes: BTreeMap<String, Option<Entry>>,
    expected: ExpectedHead,
) -> Result<CommitId, Error> {
    r.commit_changes("main", changes, expected, "m", BTreeMap::new())
        .await
}

async fn read(r: &Repository, path: &str) -> Option<String> {
    r.get("main", path)
        .await
        .unwrap()
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
}

/// F2's reproduction: two writers read the same head and change the same
/// file. Before design 0017 both succeeded and the first change was lost.
#[tokio::test]
async fn a_second_writer_of_the_same_path_gets_head_moved() {
    let r = repo().await;
    let base = commit(
        &r,
        puts(&r, &[("orders.csv", "v0")]).await,
        ExpectedHead::Any,
    )
    .await
    .unwrap();

    let first = commit(
        &r,
        puts(&r, &[("orders.csv", "a")]).await,
        ExpectedHead::Paths(base),
    )
    .await
    .unwrap();
    let err = commit(
        &r,
        puts(&r, &[("orders.csv", "b"), ("other.csv", "b")]).await,
        ExpectedHead::Paths(base),
    )
    .await
    .unwrap_err();
    match err {
        Error::HeadMoved {
            branch,
            expected,
            head,
            paths,
        } => {
            assert_eq!(branch, "main");
            assert_eq!(expected, base);
            assert_eq!(head, first);
            assert_eq!(
                paths,
                vec!["orders.csv".to_owned()],
                "only the changed path"
            );
        }
        e => panic!("expected HeadMoved, got {e:?}"),
    }
    assert_eq!(read(&r, "orders.csv").await.as_deref(), Some("a"), "kept");
    assert_eq!(read(&r, "other.csv").await, None, "nothing of it committed");
    assert_eq!(r.resolve("main").await.unwrap(), first);
}

#[tokio::test]
async fn writers_of_different_paths_both_succeed() {
    let r = repo().await;
    let base = commit(&r, puts(&r, &[("p=1/x", "0")]).await, ExpectedHead::Any)
        .await
        .unwrap();
    commit(
        &r,
        puts(&r, &[("p=1/x", "1")]).await,
        ExpectedHead::Paths(base),
    )
    .await
    .unwrap();
    commit(
        &r,
        puts(&r, &[("p=2/x", "2")]).await,
        ExpectedHead::Paths(base),
    )
    .await
    .unwrap();
    assert_eq!(read(&r, "p=1/x").await.as_deref(), Some("1"));
    assert_eq!(read(&r, "p=2/x").await.as_deref(), Some("2"));
}

#[tokio::test]
async fn exact_fails_on_any_move_and_any_never_checks() {
    let r = repo().await;
    let base = commit(&r, puts(&r, &[("a", "0")]).await, ExpectedHead::Any)
        .await
        .unwrap();
    let moved = commit(&r, puts(&r, &[("b", "1")]).await, ExpectedHead::Exact(base))
        .await
        .unwrap();
    let err = commit(&r, puts(&r, &[("c", "2")]).await, ExpectedHead::Exact(base))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::HeadMoved { head, paths, .. } if *head == moved && paths.is_empty()),
        "{err:?}"
    );
    assert_eq!(
        err.to_string(),
        format!("branch main moved from {base} to {moved}")
    );
    // Exact on the current head passes; Any applies to whatever the head is.
    commit(
        &r,
        puts(&r, &[("c", "2")]).await,
        ExpectedHead::Exact(moved),
    )
    .await
    .unwrap();
    commit(&r, puts(&r, &[("b", "3")]).await, ExpectedHead::Any)
        .await
        .unwrap();
    assert_eq!(read(&r, "b").await.as_deref(), Some("3"));
}

/// A delete is a change to its path, on either side.
#[tokio::test]
async fn deletes_count_as_changes() {
    let r = repo().await;
    let base = commit(
        &r,
        puts(&r, &[("a", "0"), ("b", "0")]).await,
        ExpectedHead::Any,
    )
    .await
    .unwrap();
    // Someone deletes `a`; our write of `a` was based on it existing.
    commit(
        &r,
        BTreeMap::from([("a".to_owned(), None)]),
        ExpectedHead::Paths(base),
    )
    .await
    .unwrap();
    let err = commit(&r, puts(&r, &[("a", "1")]).await, ExpectedHead::Paths(base))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::HeadMoved { paths, .. } if paths == &["a"]),
        "{err:?}"
    );
    // Our delete of `b` conflicts with someone's write of it.
    let head = r.resolve("main").await.unwrap();
    commit(&r, puts(&r, &[("b", "1")]).await, ExpectedHead::Paths(head))
        .await
        .unwrap();
    let err = commit(
        &r,
        BTreeMap::from([("b".to_owned(), None)]),
        ExpectedHead::Paths(head),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, Error::HeadMoved { paths, .. } if paths == &["b"]),
        "{err:?}"
    );
}

/// The check compares content, not ancestry: identical bytes are no change,
/// and a reset to an unrelated commit with the same content passes `Paths`.
#[tokio::test]
async fn paths_compares_content_not_ancestry() {
    let r = repo().await;
    let base = commit(
        &r,
        puts(&r, &[("a", "same"), ("z", "0")]).await,
        ExpectedHead::Any,
    )
    .await
    .unwrap();
    // Rewriting `a` with identical bytes, then changing only `z`.
    commit(&r, puts(&r, &[("a", "same")]).await, ExpectedHead::Any)
        .await
        .unwrap_err(); // no-changes: identical content
    commit(&r, puts(&r, &[("z", "1")]).await, ExpectedHead::Any)
        .await
        .unwrap();
    commit(
        &r,
        puts(&r, &[("a", "mine")]).await,
        ExpectedHead::Paths(base),
    )
    .await
    .unwrap();

    // An unrelated history whose `a` equals the one we based our change on.
    r.create_branch("other", "main").await.unwrap();
    r.commit_changes(
        "other",
        puts(&r, &[("a", "same"), ("q", "x")]).await,
        ExpectedHead::Any,
        "other",
        BTreeMap::new(),
    )
    .await
    .unwrap();
    let seen = r.resolve("other").await.unwrap(); // a = "same"
    r.reset_hard("main", "other").await.unwrap();
    commit(
        &r,
        puts(&r, &[("a", "again")]).await,
        ExpectedHead::Paths(base),
    )
    .await
    .unwrap();
    assert_ne!(seen, base);
    assert_eq!(read(&r, "a").await.as_deref(), Some("again"));
}

#[tokio::test]
async fn an_unknown_expected_commit_is_not_found() {
    let r = repo().await;
    commit(&r, puts(&r, &[("a", "0")]).await, ExpectedHead::Any)
        .await
        .unwrap();
    let ghost: CommitId = "0".repeat(64).parse().unwrap();
    let err = commit(
        &r,
        puts(&r, &[("a", "1")]).await,
        ExpectedHead::Paths(ghost),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");
}

#[derive(Debug, Default)]
struct Recorder(Mutex<Vec<RefEvent>>);

impl RefObserver for Recorder {
    fn ref_moved(&self, event: &RefEvent) {
        self.0.lock().unwrap().push(event.clone());
    }
}

/// The audit event records the expected head and the check; `before` is
/// still the actual previous head.
#[tokio::test]
async fn the_audit_event_records_the_check() {
    let rec = Arc::new(Recorder::default());
    let catalog = Catalog::new(Arc::new(InMemory::new()), "").with_observer(rec.clone(), 10);
    let r = catalog.create("lake", "main").await.unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    let base = r.resolve("main").await.unwrap();
    let moved = commit(&r, puts(&r, &[("b", "1")]).await, ExpectedHead::Any)
        .await
        .unwrap();
    let c = commit(&r, puts(&r, &[("a", "1")]).await, ExpectedHead::Paths(base))
        .await
        .unwrap();
    r.put("main", "s", Bytes::from("s")).await.unwrap();
    r.commit("main", "staged", BTreeMap::new()).await.unwrap();

    let events = std::mem::take(&mut *rec.0.lock().unwrap());
    let commits: Vec<_> = events.iter().filter(|e| e.op == "commit").collect();
    assert_eq!(commits.len(), 3);
    assert_eq!(
        (commits[0].expected_head, commits[0].check),
        (None, Some("any"))
    );
    assert_eq!(
        (commits[1].before, commits[1].after),
        (Some(moved), Some(c))
    );
    assert_eq!(
        (commits[1].expected_head, commits[1].check),
        (Some(base), Some("paths"))
    );
    let v = serde_json::to_value(commits[1]).unwrap();
    assert_eq!(v["expected_head"], base.to_string());
    assert_eq!(v["check"], "paths");
    // A staged commit has no expected head: the fields are left out.
    let v = serde_json::to_value(commits[2]).unwrap();
    assert!(v.get("expected_head").is_none() && v.get("check").is_none());
}

/// Concurrent writers from one head, across seeds: writers of disjoint paths
/// all succeed; of one path, exactly one succeeds and the others get
/// `HeadMoved` naming it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writers_lose_nothing_silently() {
    for seed in 0..6u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let r = repo().await;
        let base = commit(&r, puts(&r, &[("shared", "0")]).await, ExpectedHead::Any)
            .await
            .unwrap();
        let n = rng.random_range(4..9usize);
        // Each writer writes its own partition; some also write `shared`.
        let writers: Vec<(usize, bool)> = (0..n).map(|i| (i, rng.random_bool(0.5))).collect();
        let sharing = writers.iter().filter(|(_, s)| *s).count();
        let tasks: Vec<_> = writers
            .iter()
            .map(|&(i, shares)| {
                let r = r.clone();
                tokio::spawn(async move {
                    let mut files = vec![(format!("part={i}/x"), format!("w{i}"))];
                    if shares {
                        files.push(("shared".into(), format!("w{i}")));
                    }
                    let mut changes = BTreeMap::new();
                    for (p, s) in files {
                        changes.insert(p, Some(up(&r, &s).await));
                    }
                    (
                        i,
                        shares,
                        commit(&r, changes, ExpectedHead::Paths(base)).await,
                    )
                })
            })
            .collect();
        let mut won_shared = Vec::new();
        for t in tasks {
            let (i, shares, res) = t.await.unwrap();
            match res {
                Ok(_) => {
                    assert_eq!(
                        read(&r, &format!("part={i}/x")).await,
                        Some(format!("w{i}"))
                    );
                    if shares {
                        won_shared.push(i);
                    }
                }
                Err(Error::HeadMoved { paths, .. }) => {
                    assert!(shares, "seed {seed}: writer {i} of disjoint paths failed");
                    assert_eq!(paths, vec!["shared".to_owned()], "seed {seed}");
                    assert_eq!(read(&r, &format!("part={i}/x")).await, None);
                }
                Err(e) => panic!("seed {seed}: writer {i}: {e}"),
            }
        }
        if sharing > 0 {
            assert_eq!(won_shared.len(), 1, "seed {seed}: {won_shared:?}");
            let w = won_shared[0];
            assert_eq!(
                read(&r, "shared").await,
                Some(format!("w{w}")),
                "seed {seed}"
            );
        }
    }
}
