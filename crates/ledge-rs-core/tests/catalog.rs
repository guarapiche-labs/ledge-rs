//! #187: a repository deleted and recreated through one catalog (replica) must
//! not keep being served from a stale handle by another catalog.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{Cache, Catalog, FsckOptions, ProblemKind};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{ObjectStoreExt, PutPayload};

/// Two "replicas": catalogs on one store, each with its own cache.
fn replicas() -> (Arc<InMemory>, Catalog, Catalog) {
    let store = Arc::new(InMemory::new());
    let a = Catalog::new(store.clone(), "").with_cache(Cache::new(64 << 20));
    let b = Catalog::new(store.clone(), "").with_cache(Cache::new(64 << 20));
    (store, a, b)
}

#[tokio::test]
async fn recreated_repository_is_reopened_by_another_replica() {
    let (_, a, b) = replicas();
    a.create("sales", "main").await.unwrap();
    let held = b.get("sales").await.unwrap();
    held.ensure_exists().await.unwrap(); // b's settings cache is warm
    assert_eq!(held.config().default_branch, "main");

    a.delete("sales").await.unwrap();
    let new = a.create("sales", "trunk").await.unwrap();
    assert_eq!(
        b.get("sales").await.unwrap().config().default_branch,
        "main",
        "within the settings cache, b may still serve its handle"
    );
    held.forget_cached_settings(); // ...until it expires (10 s in production)

    let seen = b.get("sales").await.unwrap();
    assert_eq!(seen.config().default_branch, "trunk", "stale handle kept");
    assert_eq!(seen.config().created_ms, new.config().created_ms);
}

#[tokio::test]
async fn deleted_repository_is_not_found_by_another_replica() {
    let (_, a, b) = replicas();
    a.create("sales", "main").await.unwrap();
    let held = b.get("sales").await.unwrap();
    held.ensure_exists().await.unwrap();
    a.delete("sales").await.unwrap();
    held.forget_cached_settings();
    // Used to deadlock: the cache's read guard was held while taking the
    // write lock to drop the handle, which also blocked every later access.
    let got = tokio::time::timeout(std::time::Duration::from_secs(10), b.get("sales"))
        .await
        .expect("Catalog::get deadlocked");
    assert!(matches!(got, Err(ledge_rs_core::Error::NotFound(_))));
    let again = tokio::time::timeout(std::time::Duration::from_secs(10), b.list())
        .await
        .expect("catalog stuck after a deleted repository was seen");
    assert_eq!(again.unwrap(), Vec::<String>::new());
}

/// The mechanism behind #187: a stale handle keeps its cache namespace, and
/// tree writes skip nodes already in the cache. If a tree node of the deleted
/// repository is produced again (here: a client re-commits an entry it kept,
/// whose data object exists again), the stale handle would skip writing it and
/// the recreated repository would point at a missing node.
#[tokio::test]
async fn recreated_repository_never_misses_nodes_written_through_another_replica() {
    let (store, a, b) = replicas();
    a.create("sales", "main").await.unwrap();
    let old = b.get("sales").await.unwrap();
    old.set_protected_branches(vec![]).await.unwrap();
    let entry = old.upload(Bytes::from_static(b"kept")).await.unwrap();
    let change = BTreeMap::from([("kept.csv".to_owned(), Some(entry.clone()))]);
    old.commit_changes(
        "main",
        change.clone(),
        ledge_rs_core::ExpectedHead::Any,
        "first life",
        BTreeMap::new(),
    )
    .await
    .unwrap();

    a.delete("sales").await.unwrap();
    a.create("sales", "main")
        .await
        .unwrap()
        .set_protected_branches(vec![])
        .await
        .unwrap();
    // The entry's data object exists again in the new repository.
    store
        .put(
            &Path::from(format!("repos/sales/{}", entry.address)),
            PutPayload::from_static(b"kept"),
        )
        .await
        .unwrap();
    old.forget_cached_settings();

    b.get("sales")
        .await
        .unwrap()
        .commit_changes(
            "main",
            change,
            ledge_rs_core::ExpectedHead::Any,
            "second life",
            BTreeMap::new(),
        )
        .await
        .unwrap();

    let report = a
        .get("sales")
        .await
        .unwrap()
        .fsck(&FsckOptions::default())
        .await
        .unwrap();
    assert!(
        !report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::NodeMissing),
        "{report:?}"
    );
    assert!(report.is_clean(), "{report:?}");
}

/// Recreating a repository, however quickly, always yields a new incarnation
/// (distinct `created_ms`), even when nothing else differs.
#[tokio::test]
async fn back_to_back_recreations_are_distinct_incarnations() {
    let (_, a, _) = replicas();
    let mut seen = std::collections::HashSet::new();
    for _ in 0..200 {
        let r = a.create("sales", "main").await.unwrap();
        assert!(seen.insert(r.config().created_ms), "created_ms repeated");
        a.delete("sales").await.unwrap();
    }
}
