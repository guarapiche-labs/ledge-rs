//! The storage audit sink's writer (design 0012): batches, the wake-up at a
//! full batch, and what a failed flush leaves behind (#348, #362).

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::stream::BoxStream;
use ledge_rs_core::{
    AuditFilter, AuditKey, AuditWriter, Error, MAX_BATCH_EVENTS, Store, read_audit_events,
    verify_audit_log,
};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

const MANIFEST: &str = "_ledge/audit/streams.json";

/// How the next put to a matching path fails.
#[derive(Clone, Copy, Debug)]
enum Fail {
    /// Never reaches the store.
    Unapplied,
    /// Applied, but the caller sees an error (a lost response).
    Applied,
}

/// `InMemory` that fails the next put to a path containing a needle.
#[derive(Debug, Default)]
struct Flaky {
    inner: InMemory,
    next: Mutex<Option<(String, Fail)>>,
}

impl Flaky {
    fn fail_next(&self, needle: &str, how: Fail) {
        *self.next.lock().unwrap() = Some((needle.to_owned(), how));
    }
}

impl std::fmt::Display for Flaky {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Flaky({})", self.inner)
    }
}

fn store_error() -> object_store::Error {
    object_store::Error::Generic {
        store: "Flaky",
        source: "connection reset".into(),
    }
}

#[async_trait::async_trait]
impl ObjectStore for Flaky {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        let how = {
            let mut next = self.next.lock().unwrap();
            match next.as_ref() {
                Some((needle, _)) if location.as_ref().contains(needle.as_str()) => {
                    next.take().map(|(_, how)| how)
                }
                _ => None,
            }
        };
        match how {
            None => self.inner.put_opts(location, payload, opts).await,
            Some(Fail::Unapplied) => Err(store_error()),
            Some(Fail::Applied) => {
                self.inner.put_opts(location, payload, opts).await?;
                Err(store_error())
            }
        }
    }
    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }
    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.inner.get_opts(location, options).await
    }
    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

fn key() -> AuditKey {
    AuditKey::new(&"k".repeat(32), None).unwrap()
}

/// An event line numbered `i`.
fn line(i: usize) -> String {
    format!(r#"{{"v":1,"kind":"request","time":{i},"repo":"r","status":200}}"#)
}

/// A writer for replica `pod` over a fresh `Flaky` store.
fn writer() -> (Arc<Flaky>, Store, AuditWriter) {
    let flaky = Arc::new(Flaky::default());
    let store = Store::new(flaky.clone(), "");
    let w = AuditWriter::new(store.clone(), key(), Some("pod".into()));
    (flaky, store, w)
}

/// The `time` of every stored event, in order.
async fn times(store: &Store) -> Vec<i64> {
    read_audit_events(store, &AuditFilter::default())
        .await
        .unwrap()
        .iter()
        .map(|e| e["time"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn a_full_batch_wakes_the_flusher_and_large_backlogs_split() {
    let (_, store, w) = writer();
    assert_eq!(format!("{w:?}"), r#"AuditWriter { replica: "pod", .. }"#);
    for i in 0..MAX_BATCH_EVENTS {
        w.push_line(line(i));
    }
    // The wake-up was sent as the batch filled: waiting now returns at once.
    tokio::time::timeout(std::time::Duration::from_secs(5), w.notified())
        .await
        .expect("a full batch wakes the flusher");
    for i in MAX_BATCH_EVENTS..MAX_BATCH_EVENTS + 5 {
        w.push_line(line(i));
    }
    assert_eq!(w.pending_len(), MAX_BATCH_EVENTS + 5);
    let keys = w.flush().await.unwrap();
    assert_eq!(keys.len(), 2, "one full batch, then the rest: {keys:?}");
    assert!(keys[0].ends_with("/pod/000000000001.jsonl"), "{keys:?}");
    assert!(keys[1].ends_with("/pod/000000000002.jsonl"), "{keys:?}");
    assert_eq!(w.pending_len(), 0);
    assert_eq!(
        w.flush().await.unwrap(),
        Vec::<String>::new(),
        "nothing left"
    );
    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
    assert_eq!(
        (rep.batches, rep.events),
        (2, (MAX_BATCH_EVENTS + 5) as u64)
    );
}

#[tokio::test]
async fn a_batch_that_failed_to_store_is_kept_in_order_for_the_next_flush() {
    let (flaky, store, w) = writer();
    w.push_line(line(1));
    w.push_line(line(2));
    flaky.fail_next("/pod/", Fail::Unapplied);
    assert!(matches!(w.flush().await, Err(Error::Store(_))));
    assert_eq!(w.pending_len(), 2, "nothing was lost");
    w.push_line(line(3)); // arrived meanwhile: goes after the kept ones
    assert_eq!(w.flush().await.unwrap().len(), 2);
    assert_eq!(times(&store).await, vec![1, 2, 3]);
    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
}

#[tokio::test]
async fn a_tampered_manifest_is_never_overwritten() {
    let (_, store, w) = writer();
    w.push_line(line(1));
    w.flush().await.unwrap();
    let (good, _) = store.get(MANIFEST).await.unwrap().unwrap();

    // A second, unregistered replica must refuse to overwrite a tampered manifest.
    let w2 = AuditWriter::new(store.clone(), key(), Some("pod-b".into()));

    // Not JSON.
    store
        .put(MANIFEST, Bytes::from_static(b"not json"))
        .await
        .unwrap();
    w2.push_line(line(2));
    let e = w2.flush().await.unwrap_err();
    assert!(
        matches!(&e, Error::Corrupt { reason, .. } if reason.contains("invalid JSON")),
        "{e}"
    );
    assert_eq!(
        store.get(MANIFEST).await.unwrap().unwrap().0,
        "not json",
        "left as found"
    );

    // Valid JSON with a forged registration and a MAC that doesn't match.
    let forged = String::from_utf8(good.to_vec())
        .unwrap()
        .replace(r#""head_seq":0"#, r#""head_seq":9"#);
    store.put(MANIFEST, Bytes::from(forged)).await.unwrap();
    w2.push_line(line(3));
    let e = w2.flush().await.unwrap_err();
    assert!(
        matches!(&e, Error::Corrupt { reason, .. } if reason.contains("invalid MAC")),
        "{e}"
    );
}

#[tokio::test]
async fn a_batch_is_never_overwritten_and_an_existing_entry_is_kept() {
    // Two writers on one replica id (a misconfiguration; the server's ids
    // are `<hostname>-<ulid>`).
    let store = Store::new(Arc::new(InMemory::new()), "");
    let a = AuditWriter::new(store.clone(), key(), Some("same".into()));
    let mut written = Vec::new();
    for i in 0..3 {
        a.push_line(line(i));
        written.extend(a.flush().await.unwrap());
    }
    // Simulate a legacy v0.1 manifest entry pointing at batch 3.
    let (raw, _) = store.get(MANIFEST).await.unwrap().unwrap();
    let mut m: ledge_rs_core::audit::StreamManifest = serde_json::from_slice(&raw).unwrap();
    m.streams.insert(
        "same".into(),
        ledge_rs_core::audit::StreamHead {
            head_seq: 3,
            head_key: written[2].clone(),
            head_hash: "legacy-hash".into(),
            updated_ms: 123,
        },
    );
    m.mac = None;
    let body = serde_json::to_vec(&m).unwrap();
    m.mac = Some(key().seal(MANIFEST, &body));
    store
        .put(MANIFEST, Bytes::from(serde_json::to_vec(&m).unwrap()))
        .await
        .unwrap();

    let b = AuditWriter::new(store.clone(), key(), Some("same".into()));
    b.push_line(line(9));
    let e = b.flush().await.unwrap_err();
    assert!(
        matches!(&e, Error::Corrupt { reason, .. } if reason.contains("already exists")),
        "{e}"
    );
    assert_eq!(b.pending_len(), 1);
    // With that key free (as on another day), b's batch lands, but registration
    // leaves the existing legacy manifest entry untouched.
    store.delete(&written[0]).await.unwrap();
    assert_eq!(b.flush().await.unwrap(), vec![written[0].clone()]);
    let (m, _) = store.get(MANIFEST).await.unwrap().unwrap();
    let m: serde_json::Value = serde_json::from_slice(&m).unwrap();
    assert_eq!(m["streams"]["same"]["head_seq"], 3);
    assert_eq!(m["streams"]["same"]["head_key"], written[2].as_str());
}

/// #362 + #191: a failed W1 head-file put keeps the batch stored, does not
/// register (W2) until W1 succeeds, and writes no event twice.
#[tokio::test]
async fn a_failed_head_file_write_defers_registration_and_writes_no_event_twice() {
    let (flaky, store, w) = writer();
    w.push_line(line(1));
    flaky.fail_next("_ledge/audit-heads/", Fail::Unapplied);
    assert!(matches!(w.flush().await, Err(Error::Store(_))));
    assert_eq!(w.pending_len(), 0, "the batch is stored");
    assert!(
        store.get(MANIFEST).await.unwrap().is_none(),
        "W2 must not run before W1 succeeds"
    );
    // An idle flush finishes W1 and W2.
    assert_eq!(w.flush().await.unwrap(), Vec::<String>::new());
    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
    assert!(rep.notices.is_empty(), "{:?}", rep.notices);
    w.push_line(line(2));
    w.flush().await.unwrap();
    assert_eq!(times(&store).await, vec![1, 2]);
    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
    assert_eq!((rep.batches, rep.events), (2, 2));
}

/// #362: a stored batch stays stored when only the manifest update fails;
/// its events were written twice before.
#[tokio::test]
async fn a_failed_manifest_update_writes_no_event_twice() {
    let (flaky, store, w) = writer();
    w.push_line(line(1));
    flaky.fail_next(MANIFEST, Fail::Unapplied);
    assert!(matches!(w.flush().await, Err(Error::Store(_))));
    assert_eq!(w.pending_len(), 0, "the batch is stored");
    // An idle flush records the head it missed.
    assert_eq!(w.flush().await.unwrap(), Vec::<String>::new());
    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
    w.push_line(line(2));
    w.flush().await.unwrap();
    assert_eq!(times(&store).await, vec![1, 2]);
    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
    assert_eq!((rep.batches, rep.events), (2, 2));
}

/// #362: a batch put that was applied but reported as failed is recognised
/// on the retry; before, every later flush failed with "already exists" and
/// the stream stopped for good.
#[tokio::test]
async fn an_ambiguous_batch_write_is_recognised_and_the_stream_goes_on() {
    let (flaky, store, w) = writer();
    w.push_line(line(1));
    flaky.fail_next("/pod/", Fail::Applied);
    assert!(matches!(w.flush().await, Err(Error::Store(_))));
    assert_eq!(w.pending_len(), 1, "held until it is known to be stored");
    w.push_line(line(2));
    let keys = w.flush().await.unwrap();
    assert_eq!(keys.len(), 2, "the held batch, then the new one: {keys:?}");
    assert_eq!(w.pending_len(), 0);
    assert_eq!(times(&store).await, vec![1, 2]);
    let rep = verify_audit_log(&store, &key()).await.unwrap();
    assert!(rep.is_clean(), "{:?}", rep.problems);
    assert_eq!((rep.batches, rep.events), (2, 2));
}

/// The same retry when the failed put was not applied: written once, then.
#[tokio::test]
async fn a_batch_write_that_never_arrived_is_written_on_the_retry() {
    let (flaky, store, w) = writer();
    w.push_line(line(1));
    flaky.fail_next("/pod/", Fail::Unapplied);
    assert!(w.flush().await.is_err());
    assert_eq!(w.flush().await.unwrap().len(), 1);
    assert_eq!(times(&store).await, vec![1]);
    assert!(verify_audit_log(&store, &key()).await.unwrap().is_clean());
}

#[tokio::test]
async fn replica_ids_are_safe_path_segments() {
    let store = Store::new(Arc::new(InMemory::new()), "");
    let w = AuditWriter::new(store.clone(), key(), Some("ns/pod 1:é".into()));
    assert_eq!(w.replica(), "ns-pod-1--");
    let long = AuditWriter::new(store.clone(), key(), Some("x".repeat(100)));
    assert_eq!(long.replica().len(), 48);
    // Empty: a generated id.
    let generated = AuditWriter::new(store, key(), Some(String::new()));
    assert_ne!(generated.replica(), "");
    assert!(
        generated
            .replica()
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "{}",
        generated.replica()
    );
}
