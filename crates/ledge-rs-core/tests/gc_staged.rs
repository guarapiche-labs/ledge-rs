//! #389: GC keeps the data of every uncommitted file. Reading all staging
//! tokens into one map by path let one branch's file hide another's, and GC
//! deleted the hidden one's data.

mod slow_store;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_core::{FsckOptions, GcOptions, RepoOptions, Repository, TreeConfig};
use slow_store::{Latency, SlowStore};

const DELETE_NOW: GcOptions = GcOptions {
    grace: Duration::ZERO,
    dry_run: false,
};

async fn repo() -> (Arc<SlowStore>, Repository) {
    let store = SlowStore::new(Latency::NONE);
    let r = Repository::create(
        store.clone(),
        "",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    (store, r)
}

async fn no_problems(r: &Repository) {
    let rep = r.fsck(&FsckOptions::default()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
}

#[tokio::test]
async fn branches_with_the_same_uncommitted_path_all_keep_their_data() {
    let (_, r) = repo().await;
    let branches = ["a", "b", "c", "d"];
    for b in branches {
        r.create_branch(b, "main").await.unwrap();
        r.put(b, "report.csv", Bytes::from(b)).await.unwrap();
    }
    let rep = r.gc(DELETE_NOW).await.unwrap();
    assert_eq!((rep.live_data, rep.data_deleted), (4, 0), "{rep:?}");
    no_problems(&r).await;
    for b in branches {
        r.commit(b, "c", BTreeMap::new()).await.unwrap();
        assert_eq!(r.get(b, "report.csv").await.unwrap().unwrap(), b);
    }
}

/// One branch: a commit has sealed `f` and is about to read it when a newer
/// `f` is staged. Both are referenced, by different tokens.
#[tokio::test]
async fn a_newer_write_does_not_hide_the_one_being_committed() {
    let (store, r) = repo().await;
    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "f", Bytes::from("old")).await.unwrap();
    let pause = store.pause_get("_ledge/staging/", 0);
    let commit = {
        let r = r.clone();
        tokio::spawn(async move { r.commit("dev", "old", BTreeMap::new()).await })
    };
    pause.reached.notified().await; // sealed, not read yet
    r.put("dev", "f", Bytes::from("new")).await.unwrap();
    r.gc(DELETE_NOW).await.unwrap();
    pause.release.notify_one();
    let id = commit.await.unwrap().unwrap();
    assert_eq!(r.get(&id.to_string(), "f").await.unwrap().unwrap(), "old");
    assert_eq!(r.get("dev", "f").await.unwrap().unwrap(), "new");
    no_problems(&r).await;
}
