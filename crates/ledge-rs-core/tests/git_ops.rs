//! Git-style operations: ref expressions, id prefixes, reset, revert, object options.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{
    Error, MergeOptions, ObjectOptions, RepoOptions, Repository, ResetScope, TreeConfig,
};
use object_store::memory::InMemory;

async fn repo() -> Repository {
    let r = Repository::create(
        Arc::new(InMemory::new()),
        "",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    // Tests write to main directly; protection has its own tests.
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

fn b(s: &'static str) -> Bytes {
    Bytes::from_static(s.as_bytes())
}

async fn read(r: &Repository, reference: &str, path: &str) -> Option<Vec<u8>> {
    r.get(reference, path).await.unwrap().map(|b| b.to_vec())
}

#[tokio::test]
async fn ref_expressions_and_prefixes() {
    let r = repo().await;
    let root = r.resolve("main").await.unwrap();
    r.put("main", "a", b("1")).await.unwrap();
    let c1 = r.commit("main", "c1", BTreeMap::new()).await.unwrap();
    r.put("main", "a", b("2")).await.unwrap();
    let c2 = r.commit("main", "c2", BTreeMap::new()).await.unwrap();
    r.create_branch("side", &c1.to_string()).await.unwrap();
    r.put("side", "s", b("s")).await.unwrap();
    let s1 = r.commit("side", "s1", BTreeMap::new()).await.unwrap();
    let m = r
        .merge("side", "main", &MergeOptions::default())
        .await
        .unwrap();

    assert_eq!(r.resolve("main").await.unwrap(), m);
    assert_eq!(r.resolve("main~").await.unwrap(), c2);
    assert_eq!(r.resolve("main^").await.unwrap(), c2);
    assert_eq!(r.resolve("main^2").await.unwrap(), s1);
    assert_eq!(r.resolve("main~2").await.unwrap(), c1);
    assert_eq!(r.resolve("main^2~1").await.unwrap(), c1);
    assert_eq!(r.resolve("main~3").await.unwrap(), root);
    assert_eq!(r.resolve("main^0").await.unwrap(), m);
    assert!(matches!(
        r.resolve("main~4").await.unwrap_err(),
        Error::NotFound(_)
    ));
    assert_eq!(read(&r, "main~1", "a").await.as_deref(), Some(&b"2"[..]));

    let full = c2.to_string();
    assert_eq!(r.resolve(&full[..8]).await.unwrap(), c2);
    assert_eq!(r.resolve(&full[..8].to_uppercase()).await.unwrap(), c2);
    assert_eq!(r.resolve(&format!("{}~1", &full[..10])).await.unwrap(), c1);
    assert!(
        matches!(r.resolve(&full[..3]).await.unwrap_err(), Error::NotFound(_)),
        "too short"
    );
    assert!(matches!(
        r.resolve("~1").await.unwrap_err(),
        Error::Invalid { .. }
    ));
}

#[tokio::test]
async fn ambiguous_prefix_is_reported() {
    let r = repo().await;
    // Make many commits until two share a 4-hex prefix shard and prefix... cheaper: find two sharing 4 chars.
    let mut ids = Vec::new();
    for i in 0..2000 {
        r.put("main", "x", Bytes::from(i.to_string()))
            .await
            .unwrap();
        ids.push(
            r.commit("main", "c", BTreeMap::new())
                .await
                .unwrap()
                .to_string(),
        );
    }
    let mut seen = std::collections::HashMap::new();
    let pair = ids.iter().find_map(|id| {
        seen.insert(id[..4].to_string(), id.clone())
            .map(|_| id[..4].to_string())
    });
    let prefix = pair.expect("2000 commits over 65536 4-hex prefixes almost surely collide");
    assert!(matches!(
        r.resolve(&prefix).await.unwrap_err(),
        Error::Invalid { .. }
    ));
}

#[tokio::test]
async fn reset_scopes() {
    let r = repo().await;
    r.put("main", "keep", b("k")).await.unwrap();
    r.commit("main", "seed", BTreeMap::new()).await.unwrap();
    for p in ["d/1", "d/2", "e/1", "keep"] {
        r.put("main", p, b("new")).await.unwrap();
    }
    r.reset("main", ResetScope::Path("keep".into()))
        .await
        .unwrap();
    assert_eq!(read(&r, "main", "keep").await.as_deref(), Some(&b"k"[..]));
    r.reset("main", ResetScope::Prefix("d/".into()))
        .await
        .unwrap();
    let left: Vec<_> = r
        .uncommitted("main")
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.path)
        .collect();
    assert_eq!(left, vec!["e/1"]);
    r.reset("main", ResetScope::All).await.unwrap();
    assert_eq!(r.uncommitted("main").await.unwrap(), vec![]);
}

#[tokio::test]
async fn reset_hard_moves_the_branch() {
    let r = repo().await;
    r.put("main", "a", b("1")).await.unwrap();
    let c1 = r.commit("main", "c1", BTreeMap::new()).await.unwrap();
    r.put("main", "a", b("2")).await.unwrap();
    r.commit("main", "c2", BTreeMap::new()).await.unwrap();
    r.put("main", "dirty", b("x")).await.unwrap();
    assert_eq!(r.reset_hard("main", "main~1").await.unwrap(), c1);
    assert_eq!(r.resolve("main").await.unwrap(), c1);
    assert_eq!(read(&r, "main", "a").await.as_deref(), Some(&b"1"[..]));
    assert_eq!(read(&r, "main", "dirty").await, None);
}

#[tokio::test]
async fn revert_undoes_a_commit() {
    let r = repo().await;
    r.put("main", "a", b("1")).await.unwrap();
    r.put("main", "b", b("1")).await.unwrap();
    r.commit("main", "base", BTreeMap::new()).await.unwrap();
    r.put("main", "a", b("2")).await.unwrap();
    r.delete("main", "b").await.unwrap();
    r.put("main", "c", b("new")).await.unwrap();
    let bad = r
        .commit("main", "bad change", BTreeMap::new())
        .await
        .unwrap();
    r.put("main", "d", b("later")).await.unwrap();
    r.commit("main", "later", BTreeMap::new()).await.unwrap();

    let rv = r.revert("main", &bad.to_string(), None).await.unwrap();
    let info = r.commit_info(rv).await.unwrap();
    assert!(info.message.starts_with("Revert \"bad change\""));
    assert_eq!(info.metadata.get("ledge.revert"), Some(&bad.to_string()));
    assert_eq!(read(&r, "main", "a").await.as_deref(), Some(&b"1"[..]));
    assert_eq!(read(&r, "main", "b").await.as_deref(), Some(&b"1"[..]));
    assert_eq!(read(&r, "main", "c").await, None);
    assert_eq!(
        read(&r, "main", "d").await.as_deref(),
        Some(&b"later"[..]),
        "later commit kept"
    );
}

#[tokio::test]
async fn revert_conflicts_and_merge_parents() {
    let r = repo().await;
    r.put("main", "a", b("1")).await.unwrap();
    let c1 = r.commit("main", "c1", BTreeMap::new()).await.unwrap();
    r.put("main", "a", b("2")).await.unwrap();
    r.commit("main", "c2", BTreeMap::new()).await.unwrap();
    // reverting c1 (which added a) conflicts: a changed again in c2
    match r.revert("main", &c1.to_string(), None).await.unwrap_err() {
        Error::Conflict(p) => assert_eq!(p, vec!["a"]),
        e => panic!("{e}"),
    }
    r.create_branch("f", "main").await.unwrap();
    r.put("f", "feature", b("f")).await.unwrap();
    r.commit("f", "feature", BTreeMap::new()).await.unwrap();
    let m = r
        .merge("f", "main", &MergeOptions::default())
        .await
        .unwrap();
    assert!(matches!(
        r.revert("main", &m.to_string(), None).await.unwrap_err(),
        Error::Invalid { .. }
    ));
    r.revert("main", &m.to_string(), Some(1)).await.unwrap();
    assert_eq!(read(&r, "main", "feature").await, None);
    r.put("main", "dirty", b("x")).await.unwrap();
    assert!(matches!(
        r.revert("main", "main", None).await.unwrap_err(),
        Error::DestinationDirty(_)
    ));
}

#[tokio::test]
async fn object_options_are_stored_and_part_of_identity() {
    let r = repo().await;
    let opts = ObjectOptions {
        content_type: Some("application/vnd.apache.parquet".into()),
        metadata: BTreeMap::from([("rows".into(), "10".into())]),
    };
    r.put_with("main", "t.parquet", b("x"), &opts)
        .await
        .unwrap();
    r.commit("main", "c", BTreeMap::new()).await.unwrap();
    let e = r.stat("main", "t.parquet").await.unwrap().unwrap();
    assert_eq!(e.content_type, opts.content_type);
    assert_eq!(e.metadata, opts.metadata);
    // same bytes, different metadata: a change
    r.put("main", "t.parquet", b("x")).await.unwrap();
    assert_eq!(r.uncommitted("main").await.unwrap().len(), 1);
    // same bytes, same metadata: no change
    r.reset("main", ResetScope::All).await.unwrap();
    r.put_with("main", "t.parquet", b("x"), &opts)
        .await
        .unwrap();
    assert_eq!(r.uncommitted("main").await.unwrap(), vec![]);
}

#[tokio::test]
async fn default_branch_is_protected_and_accepts_only_merges() {
    let r = Repository::create(
        Arc::new(InMemory::new()),
        "",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(r.protected_branches().await.unwrap(), vec!["main"]);
    let protected = |e: Error| matches!(e, Error::BranchProtected(_));
    assert!(protected(r.put("main", "x", b("1")).await.unwrap_err()));
    assert!(protected(r.delete("main", "x").await.unwrap_err()));
    assert!(protected(
        r.commit("main", "m", BTreeMap::new()).await.unwrap_err()
    ));
    assert!(protected(
        r.commit_changes(
            "main",
            BTreeMap::new(),
            ledge_rs_core::ExpectedHead::Any,
            "m",
            BTreeMap::new()
        )
        .await
        .unwrap_err()
    ));
    assert!(protected(
        r.reset("main", ResetScope::All).await.unwrap_err()
    ));
    assert!(protected(r.reset_hard("main", "main").await.unwrap_err()));
    assert!(protected(r.revert("main", "main", None).await.unwrap_err()));

    // The run-branch pattern still works.
    r.create_branch("run", "main").await.unwrap();
    r.put("run", "x", b("1")).await.unwrap();
    r.commit("run", "out", BTreeMap::new()).await.unwrap();
    r.merge("run", "main", &MergeOptions::default())
        .await
        .unwrap();
    assert_eq!(read(&r, "main", "x").await.as_deref(), Some(&b"1"[..]));

    // Patterns, deletion, and settings shared through repo.json.
    r.set_protected_branches(vec!["main".into(), "release-*".into()])
        .await
        .unwrap();
    r.create_branch("release-1", "main").await.unwrap();
    assert!(protected(r.delete_branch("release-1").await.unwrap_err()));
    assert!(r.is_protected("release-x").await.unwrap());
    assert!(!r.is_protected("releasex").await.unwrap());
    assert!(matches!(
        r.set_protected_branches(vec!["a/b".into()])
            .await
            .unwrap_err(),
        Error::Invalid { .. }
    ));
    r.set_protected_branches(vec![]).await.unwrap();
    r.put("main", "y", b("2")).await.unwrap();
}

#[tokio::test]
async fn author_and_committer_are_recorded_per_handle() {
    let r = repo().await;
    let ci = r.with_identity("ci-pipeline", Some("alice@example.com".into()));
    ci.put("main", "a", b("1")).await.unwrap();
    let id = ci.commit("main", "run 7", BTreeMap::new()).await.unwrap();
    let c = r.commit_info(id).await.unwrap();
    assert_eq!(
        (c.committer.as_str(), c.author.as_deref()),
        ("ci-pipeline", Some("alice@example.com"))
    );
    // The original handle is unchanged.
    assert_eq!(r.committer(), "ledge");
    r.put("main", "b", b("1")).await.unwrap();
    let c2 = r
        .commit_info(r.commit("main", "x", BTreeMap::new()).await.unwrap())
        .await
        .unwrap();
    assert_eq!((c2.committer.as_str(), c2.author), ("ledge", None));
}

/// Revert's remaining cases (#348): the root commit, parent numbers out of
/// range, the other side of a merge, reverting twice, and what the revert
/// commit records.
#[tokio::test]
async fn revert_parents_roots_and_repeats() {
    let r = repo().await;
    let root = r.resolve("main").await.unwrap();
    assert!(matches!(
        r.revert("main", &root.to_string(), None).await.unwrap_err(),
        Error::Invalid { what, .. } if what.contains("root commit")
    ));
    r.put("main", "a", b("1")).await.unwrap();
    r.commit("main", "add a\n\nbody", BTreeMap::new())
        .await
        .unwrap();
    // Read the id back, so this test doesn't depend on what `commit`
    // returns (#268 changes it).
    let c1 = r.resolve("main").await.unwrap();
    // A single-parent commit takes parent 1 or none, nothing else.
    for bad in [0, 2] {
        assert!(matches!(
            r.revert("main", &c1.to_string(), Some(bad)).await.unwrap_err(),
            Error::Invalid { what, .. } if what == "parent number"
        ));
    }
    let rv = r.revert("main", &c1.to_string(), Some(1)).await.unwrap();
    assert_eq!(read(&r, "main", "a").await, None);
    let info = r.commit_info(rv).await.unwrap();
    assert_eq!(
        info.message,
        format!("Revert \"add a\"\n\nThis reverts commit {c1}.")
    );
    assert_eq!(info.metadata["ledge.revert"], c1.to_string());
    // Reverting it again finds nothing left to undo.
    assert!(matches!(
        r.revert("main", &c1.to_string(), None).await.unwrap_err(),
        Error::NoChanges(_)
    ));

    // A merge: parent 2 reverts to the merged side, undoing main's changes.
    r.create_branch("f", "main").await.unwrap();
    r.put("f", "feature", b("f")).await.unwrap();
    r.commit("f", "feature", BTreeMap::new()).await.unwrap();
    r.put("main", "mainline", b("m")).await.unwrap();
    r.commit("main", "mainline", BTreeMap::new()).await.unwrap();
    let m = r
        .merge("f", "main", &MergeOptions::default())
        .await
        .unwrap();
    assert!(matches!(
        r.revert("main", &m.to_string(), Some(3)).await.unwrap_err(),
        Error::Invalid { what, .. } if what == "parent number"
    ));
    r.revert("main", &m.to_string(), Some(2)).await.unwrap();
    assert_eq!(read(&r, "main", "feature").await, Some(b"f".to_vec()));
    assert_eq!(read(&r, "main", "mainline").await, None);
}
