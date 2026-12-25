//! F10 of the distributed-systems review (#270), made deterministic: can a
//! stalled `put` be applied twice?
//!
//! A put stages its record under the branch's current token, then re-reads
//! the branch to check the token is still current (design 0001, "Writes").
//! If the writer stalls between the two, a commit can seal the token and
//! publish the record, and the writer, seeing a new token, writes the record
//! again. A newer write committed in between is then overwritten by the old
//! value: readers see old, new, old.
//!
//! **It can happen.** This test pauses one writer's validation read with a
//! store wrapper and shows the sequence. It asserts today's behaviour, so a
//! change to it is noticed: the fix belongs with idempotency keys (#267),
//! which let the retry recognise its own, already committed, write.

mod slow_store;

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{RepoOptions, Repository, TreeConfig};
use object_store::memory::InMemory;
use slow_store::{Latency, SlowStore};

async fn read(r: &Repository, path: &str) -> Option<String> {
    r.get("main", path)
        .await
        .unwrap()
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_put_is_applied_again_after_a_newer_write() {
    let mem = Arc::new(InMemory::new());
    let r = Repository::create(
        mem.clone(),
        "repo",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r.put("main", "seed", Bytes::from("0")).await.unwrap();
    r.commit("main", "seed", BTreeMap::new()).await.unwrap();

    // The stalled writer has its own handle, over a store that holds its
    // second read of the branch: the validation after staging the record.
    let slow = SlowStore::over(mem, Latency::NONE);
    let stalled = Repository::open(slow.clone(), "repo", RepoOptions::default())
        .await
        .unwrap();
    let pause = slow.pause_get("_ledge/refs/branches/main", 1);
    let w1 = tokio::spawn(async move { stalled.put("main", "p", Bytes::from("old")).await });
    pause.reached.notified().await;

    // Its record is staged under the current token, so a commit publishes it.
    r.commit("main", "c1", BTreeMap::new()).await.unwrap();
    assert_eq!(read(&r, "p").await.as_deref(), Some("old"));
    // A newer write of the same path, committed.
    r.put("main", "p", Bytes::from("new")).await.unwrap();
    r.commit("main", "c2", BTreeMap::new()).await.unwrap();
    assert_eq!(read(&r, "p").await.as_deref(), Some("new"));

    // The writer wakes: the token moved, so it stages its record again, and
    // reports one successful put.
    pause.release.notify_one();
    w1.await.unwrap().unwrap();
    r.commit("main", "c3", BTreeMap::new()).await.unwrap();
    // Old, new, old: the stalled write landed twice (F10).
    assert_eq!(
        read(&r, "p").await.as_deref(),
        Some("old"),
        "F10 no longer reproduces: update this test, docs/consistency.md and #270"
    );
    let messages: Vec<_> = r
        .history("main", "p", 10)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, c)| c.message)
        .collect();
    assert_eq!(messages, ["c3", "c2", "c1"]);
}
