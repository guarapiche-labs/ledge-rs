//! #383: `verify_audit_log` on a log that replicas are writing to. An intact
//! log is clean whenever a flush lands; tampering is still found.

mod slow_store;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ledge_rs_core::{AuditKey, AuditWriter, Store, verify_audit_log};
use object_store::memory::InMemory;
use slow_store::{Latency, SlowStore};

const MANIFEST: &str = "_ledge/audit/streams.json";

fn key() -> AuditKey {
    AuditKey::new(&"k".repeat(32), None).unwrap()
}

fn writer(store: &Store, replica: &str) -> AuditWriter {
    AuditWriter::new(store.clone(), key(), Some(replica.into()))
}

/// Write one batch of one event.
async fn flush(w: &AuditWriter) {
    w.push_line(r#"{"v":1,"kind":"request","time":1,"repo":"r","status":200}"#.into());
    assert_eq!(w.flush().await.unwrap().len(), 1);
}

/// The problem kinds a verify through `store` reports.
async fn kinds(store: &Store) -> Vec<String> {
    verify_audit_log(store, &key())
        .await
        .unwrap()
        .problems
        .iter()
        .map(|p| p.kind.clone())
        .collect()
}

/// A flush just before the verifier reads the manifest. Listing the batches
/// first reported `stream-truncated` (a known replica) or `stream-deleted`
/// (a new one).
#[tokio::test]
async fn a_flush_before_the_manifest_is_read_is_not_tampering() {
    for replica in ["pod-a", "pod-b"] {
        let inner = Arc::new(InMemory::new());
        let slow = SlowStore::over(inner.clone(), Latency::NONE);
        let live = Store::new(inner, "");
        let a = writer(&live, "pod-a");
        flush(&a).await;
        let pause = slow.pause_get(MANIFEST, 0);
        let verify = tokio::spawn(async move { kinds(&Store::new(slow, "")).await });
        pause.reached.notified().await;
        if replica == "pod-a" {
            flush(&a).await;
        } else {
            flush(&writer(&live, replica)).await;
        }
        pause.release.notify_one();
        assert_eq!(verify.await.unwrap(), Vec::<String>::new(), "{replica}");
    }
}

/// The lake's very first flush, between the manifest read and the listing.
#[tokio::test]
async fn the_first_flush_ever_during_a_verify_is_not_a_missing_manifest() {
    let inner = Arc::new(InMemory::new());
    let slow_list = Latency {
        list: Duration::from_millis(300),
        ..Latency::NONE
    };
    let slow = SlowStore::over(inner.clone(), slow_list);
    let verify = tokio::spawn(async move { kinds(&Store::new(slow, "")).await });
    tokio::time::sleep(Duration::from_millis(100)).await; // manifest read, listing held
    flush(&writer(&Store::new(inner, ""), "pod-a")).await;
    assert_eq!(verify.await.unwrap(), Vec::<String>::new());
}

/// Replicas flush without pause while verifies run: always clean.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verifying_a_busy_log_is_always_clean() {
    let store = Store::new(Arc::new(InMemory::new()), "");
    flush(&writer(&store, "pod-0")).await;
    let done = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (1..=3)
        .map(|i| {
            let (store, done) = (store.clone(), done.clone());
            tokio::spawn(async move {
                let w = writer(&store, &format!("pod-{i}"));
                while !done.load(Ordering::Relaxed) {
                    flush(&w).await;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
        })
        .collect();
    for round in 0..100 {
        assert_eq!(kinds(&store).await, Vec::<String>::new(), "round {round}");
    }
    done.store(true, Ordering::Relaxed);
    for w in writers {
        w.await.unwrap();
    }
}

/// Reading the manifest first hides nothing: a deleted tail, a deleted
/// stream and a deleted manifest are still reported.
#[tokio::test]
async fn deletions_are_still_reported() {
    let store = Store::new(Arc::new(InMemory::new()), "");
    let (a, b) = (writer(&store, "pod-a"), writer(&store, "pod-b"));
    flush(&a).await;
    flush(&a).await;
    flush(&b).await;
    let find = |keys: Vec<String>, end: &str| keys.into_iter().find(|k| k.ends_with(end)).unwrap();
    let keys = store.list("_ledge/audit").await.unwrap();
    let tail = find(keys.clone(), "pod-a/000000000002.jsonl");
    store.delete(&tail).await.unwrap();
    assert_eq!(kinds(&store).await, ["stream-truncated"]);
    store
        .delete(&find(keys, "pod-b/000000000001.jsonl"))
        .await
        .unwrap();
    assert_eq!(kinds(&store).await, ["stream-truncated", "stream-deleted"]);
    store.delete(MANIFEST).await.unwrap();
    assert_eq!(kinds(&store).await, ["manifest-missing"]);
}
