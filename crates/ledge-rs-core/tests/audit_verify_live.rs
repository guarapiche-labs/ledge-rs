//! #383: `verify_audit_log` on a log that replicas are writing to. An intact
//! log is clean whenever a flush lands; tampering is still found.

mod slow_store;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_core::audit::{StreamHead, StreamManifest};
use ledge_rs_core::{AuditKey, AuditWriter, Store, verify_audit_log};
use object_store::memory::InMemory;
use slow_store::{Latency, SlowStore};

const MANIFEST: &str = "_ledge/audit/streams.json";
const HEADS_PREFIX: &str = "_ledge/audit-heads";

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

/// Replicas flush back-to-back (sync mode) while verifies run: always clean.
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
    // With per-replica head files (#191), deleting `streams.json` no longer
    // hides the truncated tails of `pod-a` and `pod-b`.
    assert_eq!(
        kinds(&store).await,
        ["manifest-missing", "stream-truncated", "stream-truncated"]
    );
}

/// #191: many replicas flushing in sync mode (one event per batch) must not
/// contend on `_ledge/audit/streams.json`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_mode_across_replicas_has_no_manifest_contention() {
    let latency = Latency {
        read: Duration::from_millis(2),
        write: Duration::from_millis(2),
        list: Duration::ZERO,
    };
    let store = Store::new(SlowStore::new(latency), "");
    let replicas = 12usize;
    let batches_per_replica = 15usize;
    let handles: Vec<_> = (0..replicas)
        .map(|i| {
            let store = store.clone();
            tokio::spawn(async move {
                let w = writer(&store, &format!("pod-{i:02}"));
                for _ in 0..batches_per_replica {
                    w.push_line(
                        r#"{"v":1,"kind":"request","time":1,"repo":"r","status":200}"#.into(),
                    );
                    w.flush()
                        .await
                        .expect("sync flush should not contend on manifest");
                }
            })
        })
        .collect();
    for h in handles {
        h.await.unwrap();
    }
    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
    assert!(rep.notices.is_empty(), "{:?}", rep.notices);
    assert_eq!(rep.streams, replicas as u64);
    assert_eq!(rep.batches, (replicas * batches_per_replica) as u64);
}

/// #191: verifying during a replica's first flush paused between W0/W1 and
/// between W1/W2 never reports a problem — at most `stream-unregistered`.
#[tokio::test]
async fn verify_during_first_flush_writer_pauses_is_never_a_problem() {
    for (needle, label) in [
        ("_ledge/audit-heads/pod-b.json", "W0/W1"),
        (MANIFEST, "W1/W2"),
    ] {
        let inner = Arc::new(InMemory::new());
        let slow = SlowStore::over(inner.clone(), Latency::NONE);
        let live = Store::new(inner, "");
        flush(&writer(&live, "pod-a")).await;

        let pause = slow.pause_put(needle, 0);
        let b_store = Store::new(slow, "");
        let flushing = tokio::spawn(async move {
            let b = writer(&b_store, "pod-b");
            flush(&b).await;
        });
        pause.reached.notified().await;

        let rep = verify_audit_log(&live, &key()).await.unwrap();
        assert!(rep.is_clean(), "{label}: {:?}", rep.problems);
        assert!(
            rep.notices.iter().any(|n| n.kind == "stream-unregistered"),
            "{label}: expected notice, got {:?}",
            rep.notices
        );

        pause.release.notify_one();
        flushing.await.unwrap();

        let after = verify_audit_log(&live, &key()).await.unwrap();
        assert!(after.is_clean(), "{label} after: {:?}", after.problems);
        assert!(
            after.notices.is_empty(),
            "{label} after: {:?}",
            after.notices
        );
    }
}

/// #191: verifying paused between V1/V2 and between V2/V3 while replicas
/// flush (including a new replica) reports no problems and no notices.
#[tokio::test]
async fn verify_during_reader_pauses_is_clean() {
    for (prefix, label) in [(HEADS_PREFIX, "V1/V2"), ("_ledge/audit", "V2/V3")] {
        let inner = Arc::new(InMemory::new());
        let slow = SlowStore::over(inner.clone(), Latency::NONE);
        let live = Store::new(inner, "");
        let a = writer(&live, "pod-a");
        flush(&a).await;

        let pause = slow.pause_list_exact(prefix, 0);
        let verify_store = Store::new(slow, "");
        let verifying = tokio::spawn(async move { verify_audit_log(&verify_store, &key()).await });
        pause.reached.notified().await;

        flush(&a).await;
        flush(&writer(&live, "pod-b")).await;

        pause.release.notify_one();
        let rep = verifying.await.unwrap().unwrap();
        assert!(rep.is_clean(), "{label}: {:?}", rep.problems);
        assert!(rep.notices.is_empty(), "{label}: {:?}", rep.notices);
    }
}

/// #191: a replica that crashed between W1 and W2 produces a notice on every
/// later verify, never a failure.
#[tokio::test]
async fn replica_crashed_between_w1_and_w2_is_a_notice_never_a_failure() {
    let inner = Arc::new(InMemory::new());
    let slow = SlowStore::over(inner.clone(), Latency::NONE);
    let live = Store::new(inner, "");
    flush(&writer(&live, "pod-a")).await;

    let pause = slow.pause_put(MANIFEST, 0);
    let b_store = Store::new(slow, "");
    let crashed = tokio::spawn(async move {
        let b = writer(&b_store, "pod-b");
        flush(&b).await;
    });
    pause.reached.notified().await;
    // Simulate a hard crash before W2 writes to streams.json.
    crashed.abort();
    let _ = crashed.await;

    for round in 0..2 {
        let rep = verify_audit_log(&live, &key()).await.unwrap();
        assert!(rep.is_clean(), "round {round}: {:?}", rep.problems);
        assert_eq!(rep.streams, 2);
        assert_eq!(
            rep.notices
                .iter()
                .map(|n| n.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["stream-unregistered"],
            "round {round}: {:?}",
            rep.notices
        );
    }
}

fn seal_manifest(manifest: &mut StreamManifest) -> Bytes {
    manifest.mac = None;
    let body = serde_json::to_vec(manifest).unwrap();
    manifest.mac = Some(key().seal(MANIFEST, &body));
    Bytes::from(serde_json::to_vec(manifest).unwrap())
}

/// #191: a v0.1-style entry (`head_seq > 0`) and a registration entry side by
/// side both verify; an old-style writer's rewrite preserves the registration;
/// and nothing unexpected appears under `_ledge/audit/`.
#[tokio::test]
async fn mixed_version_manifest_and_prefix_isolation() {
    let store = Store::new(Arc::new(InMemory::new()), "");

    // Create a legacy stream `pod-old` (2 batches) with a v0.1 manifest entry
    // and no head file.
    let old = writer(&store, "pod-old");
    old.push_line(r#"{"v":1,"kind":"request","time":1,"repo":"r","status":200}"#.into());
    old.flush().await.unwrap();
    old.push_line(r#"{"v":1,"kind":"request","time":2,"repo":"r","status":200}"#.into());
    let old_k2 = old.flush().await.unwrap().remove(0);
    let (old_batch2, _) = store.get(&old_k2).await.unwrap().unwrap();
    let old_b2_hash = blake3::hash(&old_batch2).to_hex().to_string();
    store
        .delete("_ledge/audit-heads/pod-old.json")
        .await
        .unwrap();

    let mut legacy_manifest = StreamManifest {
        v: ledge_rs_core::AUDIT_SCHEMA,
        streams: std::collections::BTreeMap::from([(
            "pod-old".into(),
            StreamHead {
                head_seq: 2,
                head_key: old_k2.clone(),
                head_hash: old_b2_hash,
                updated_ms: 2,
            },
        )]),
        mac: None,
    };
    store
        .put(MANIFEST, seal_manifest(&mut legacy_manifest))
        .await
        .unwrap();

    // Now a new writer `pod-new` flushes 2 batches alongside `pod-old`.
    let new = writer(&store, "pod-new");
    new.push_line(r#"{"v":1,"kind":"request","time":3,"repo":"r","status":200}"#.into());
    new.flush().await.unwrap();
    new.push_line(r#"{"v":1,"kind":"request","time":4,"repo":"r","status":200}"#.into());
    let new_k2 = new.flush().await.unwrap().remove(0);
    let (new_batch2, _) = store.get(&new_k2).await.unwrap().unwrap();

    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
    assert!(rep.notices.is_empty(), "{:?}", rep.notices);
    assert_eq!(rep.streams, 2);

    // Every object under `_ledge/audit/` is either streams.json or a batch
    // path (so a released v0.1 verifier reports no `unexpected-object`).
    for k in store.list("_ledge/audit").await.unwrap() {
        if k == MANIFEST {
            continue;
        }
        let rest = k.strip_prefix("_ledge/audit/").unwrap();
        let parts: Vec<_> = rest.split('/').collect();
        assert_eq!(parts.len(), 3, "unexpected key under _ledge/audit: {k}");
        assert_eq!(parts[0].len(), 10, "{k}");
        assert!(
            std::path::Path::new(parts[2])
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl")),
            "{k}"
        );
    }

    // Truncating either stream is detected.
    store.delete(&old_k2).await.unwrap();
    assert_eq!(kinds(&store).await, ["stream-truncated"]);
    store.put(&old_k2, old_batch2.clone()).await.unwrap();

    store.delete(&new_k2).await.unwrap();
    assert_eq!(kinds(&store).await, ["stream-truncated"]);
    store.put(&new_k2, new_batch2).await.unwrap();

    // An old-style writer rewriting `streams.json` keeps `pod-new`'s registration.
    let (raw, _) = store.get(MANIFEST).await.unwrap().unwrap();
    let mut m: StreamManifest = serde_json::from_slice(&raw).unwrap();
    assert_eq!(m.streams["pod-new"].head_seq, 0);
    m.streams.insert(
        "pod-old".into(),
        StreamHead {
            head_seq: 2,
            head_key: old_k2,
            head_hash: blake3::hash(&old_batch2).to_hex().to_string(),
            updated_ms: 99,
        },
    );
    store.put(MANIFEST, seal_manifest(&mut m)).await.unwrap();
    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
    assert!(rep.notices.is_empty(), "{:?}", rep.notices);
}
