//! Path history (design 0008): the commits that changed a file or directory,
//! as `git log --first-parent -- <path>`.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{CommitId, MergeOptions, RepoOptions, Repository, TreeConfig};
use object_store::memory::InMemory;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

/// Tiny leaves, so directories span several leaves and share leaves with
/// their neighbours.
async fn repo() -> Repository {
    let r = Repository::create(
        Arc::new(InMemory::new()),
        "",
        "main",
        TreeConfig {
            leaf_target: 4,
            inner_target: 4,
        },
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

fn b(s: &str) -> Bytes {
    Bytes::from(s.to_owned())
}

async fn commit(r: &Repository, branch: &str, msg: &str) -> CommitId {
    r.commit(branch, msg, BTreeMap::new()).await.unwrap().id
}

async fn ids(r: &Repository, reference: &str, path: &str) -> Vec<CommitId> {
    r.history(reference, path, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

#[tokio::test]
async fn file_history_lists_the_commits_that_changed_it() {
    let r = repo().await;
    r.put("main", "a.csv", b("1")).await.unwrap();
    let c1 = commit(&r, "main", "add a").await;
    r.put("main", "b.csv", b("x")).await.unwrap();
    let _c2 = commit(&r, "main", "unrelated").await;
    r.put("main", "a.csv", b("2")).await.unwrap();
    let c3 = commit(&r, "main", "change a").await;
    // identical bytes again: not a change (same identity)
    r.put("main", "a.csv", b("2")).await.unwrap();
    r.put("main", "b.csv", b("y")).await.unwrap();
    let _c4 = commit(&r, "main", "re-upload a, change b").await;
    r.delete("main", "a.csv").await.unwrap();
    let c5 = commit(&r, "main", "delete a").await;
    r.put("main", "a.csv", b("3")).await.unwrap();
    let c6 = commit(&r, "main", "re-add a").await;

    assert_eq!(ids(&r, "main", "a.csv").await, vec![c6, c5, c3, c1]);
    // limit, and any ref expression as the start
    assert_eq!(ids(&r, "main~1", "a.csv").await, vec![c5, c3, c1]);
    let two: Vec<_> = r.history("main", "a.csv", 2).await.unwrap();
    assert_eq!(two.iter().map(|x| x.0).collect::<Vec<_>>(), vec![c6, c5]);
    assert_eq!(two[0].1.message, "re-add a");
    // a path that never existed
    assert_eq!(ids(&r, "main", "nope").await, vec![]);
    // uncommitted changes are ignored, as in log
    r.put("main", "a.csv", b("4")).await.unwrap();
    assert_eq!(ids(&r, "main", "a.csv").await, vec![c6, c5, c3, c1]);
}

#[tokio::test]
async fn directories_and_pathspec_semantics() {
    let r = repo().await;
    for i in 0..20 {
        r.put("main", &format!("other/{i:02}"), b("o"))
            .await
            .unwrap();
    }
    r.put("main", "d/x", b("1")).await.unwrap();
    let c1 = commit(&r, "main", "d/x").await;
    r.put("main", "d/sub/y", b("1")).await.unwrap();
    let c2 = commit(&r, "main", "d/sub/y").await;
    r.put("main", "other/05", b("changed")).await.unwrap();
    let _c3 = commit(&r, "main", "other").await;
    // `d` the file (sorts before `d/`), and a sibling sharing the prefix text
    r.put("main", "d", b("file")).await.unwrap();
    let c4 = commit(&r, "main", "file d").await;
    r.put("main", "d.txt", b("t")).await.unwrap();
    r.put("main", "dd/z", b("t")).await.unwrap();
    let _c5 = commit(&r, "main", "d.txt and dd/").await;
    r.delete("main", "d/sub/y").await.unwrap();
    let c6 = commit(&r, "main", "rm d/sub/y").await;

    // `d` names the file d and the directory d/
    assert_eq!(ids(&r, "main", "d").await, vec![c6, c4, c2, c1]);
    // `d/` names only the directory
    assert_eq!(ids(&r, "main", "d/").await, vec![c6, c2, c1]);
    assert_eq!(ids(&r, "main", "d/sub").await, vec![c6, c2]);
    assert_eq!(ids(&r, "main", "d/sub/y").await, vec![c6, c2]);
    // "" matches every commit that changed anything
    let all = ids(&r, "main", "").await;
    let log: Vec<_> = r.log("main", 100).await.unwrap();
    let changed: Vec<_> = log
        .iter()
        .filter(|(_, c)| !c.parents.is_empty())
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(all, changed, "the initial (empty) commit changed nothing");
}

#[tokio::test]
async fn merges_count_on_the_first_parent_line() {
    let r = repo().await;
    r.put("main", "a", b("1")).await.unwrap();
    let c1 = commit(&r, "main", "a").await;
    r.create_branch("feature", "main").await.unwrap();
    r.put("feature", "a", b("2")).await.unwrap();
    let f1 = commit(&r, "feature", "a on feature").await;
    r.put("main", "b", b("1")).await.unwrap();
    commit(&r, "main", "b").await;
    let m = r
        .merge("feature", "main", &MergeOptions::default())
        .await
        .unwrap();
    // first-parent: the merge brought the change in; the feature commit is not on main's line
    assert_eq!(ids(&r, "main", "a").await, vec![m, c1]);
    assert_eq!(ids(&r, "feature", "a").await, vec![f1, c1]);
}

#[tokio::test]
async fn pages_resume_where_the_scan_stopped() {
    let r = repo().await;
    let mut expected = Vec::new();
    for i in 0..30 {
        r.put("main", &format!("f{}", i % 3), b(&i.to_string()))
            .await
            .unwrap();
        let c = commit(&r, "main", &format!("c{i}")).await;
        if i % 3 == 0 {
            expected.push(c);
        }
    }
    expected.reverse();
    // walk with a tiny scan budget and a small page size
    let mut got = Vec::new();
    let mut start = "main".to_owned();
    let mut pages = 0;
    loop {
        let page = r.history_page(&start, "f0", 2, 4).await.unwrap();
        assert!(page.commits.len() <= 2);
        got.extend(page.commits.iter().map(|x| x.0));
        pages += 1;
        match page.next {
            Some(id) => start = format!("{id}~1"),
            None => break,
        }
    }
    assert_eq!(got, expected);
    assert!(pages > 5, "the budget split the walk ({pages} pages)");
    // a scan budget of 0 or a limit of 0 returns nothing
    assert_eq!(
        r.history_page("main", "f0", 0, 10).await.unwrap().commits,
        vec![]
    );
    assert_eq!(
        r.history_page("main", "f0", 10, 0).await.unwrap().commits,
        vec![]
    );
}

#[tokio::test]
async fn invalid_paths_are_refused() {
    let r = repo().await;
    assert!(r.history("main", "/abs", 10).await.is_err());
    assert!(r.history("main", "a\0b", 10).await.is_err());
}

/// Random histories against a brute-force oracle: a commit changed `path` iff
/// the entries matching it differ (by identity) from its first parent's.
#[tokio::test]
async fn matches_a_brute_force_oracle() {
    for seed in 0..8u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let r = repo().await;
        // a few fixed names plus fillers, so directories span several leaves
        let mut names: Vec<String> = ["a", "a/x", "a/y", "a/b/z", "ab", "a.", "b/1", "b/2", "c"]
            .map(String::from)
            .to_vec();
        names.extend((0..12).map(|i| format!("a/f{i:02}")));
        names.extend((0..12).map(|i| format!("b/g{i:02}")));
        for _ in 0..25 {
            for _ in 0..rng.random_range(1..6) {
                let p = names[rng.random_range(0..names.len())].as_str();
                if rng.random_bool(0.25) {
                    r.delete("main", p).await.unwrap();
                } else {
                    let v = rng.random_range(0..3).to_string();
                    r.put("main", p, b(&v)).await.unwrap();
                }
            }
            // commits with no effective change are allowed
            let _ = r.commit("main", "step", BTreeMap::new()).await;
        }
        let log = r.log("main", 1000).await.unwrap();
        for spec in [
            "", "a", "a/", "a/b", "a/b/", "ab", "b", "b/", "c", "a/x", "zz",
        ] {
            let matching = |p: &str| {
                spec.is_empty()
                    || p == spec
                    || p.starts_with(&if spec.ends_with('/') {
                        spec.to_owned()
                    } else {
                        format!("{spec}/")
                    })
            };
            let mut want = Vec::new();
            for (id, c) in &log {
                let here = r.list(&id.to_string(), "").await.unwrap();
                let before = match c.parents.first() {
                    Some(p) => r.list(&p.to_string(), "").await.unwrap(),
                    None => Vec::new(),
                };
                let f = |v: Vec<(String, ledge_rs_core::Entry)>| -> Vec<(String, [u8; 32])> {
                    v.into_iter()
                        .filter(|(p, _)| matching(p))
                        .map(|(p, e)| (p, e.identity()))
                        .collect()
                };
                if f(here) != f(before) {
                    want.push(*id);
                }
            }
            assert_eq!(
                ids(&r, "main", spec).await,
                want,
                "seed {seed}, path {spec:?}"
            );
        }
    }
}
