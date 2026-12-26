//! Streaming upload/download, tag deletion, repository destruction.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use ledge_rs_core::{Error, LocalStore, ObjectOptions, RepoOptions, Repository, TreeConfig};
use object_store::ObjectStore;
use object_store::memory::InMemory;

async fn repo_on(store: Arc<dyn ObjectStore>) -> Repository {
    let r = Repository::create(
        store,
        "r",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

/// `n` bytes of a deterministic pattern, delivered in 1 MiB chunks.
fn body(
    n: usize,
) -> (
    Vec<u8>,
    impl futures::Stream<Item = std::io::Result<Bytes>> + Unpin + Send,
) {
    let data: Vec<u8> = (0..n).map(|i| u8::try_from(i % 251).unwrap()).collect();
    let chunks: Vec<std::io::Result<Bytes>> = data
        .chunks(1 << 20)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    (data, futures::stream::iter(chunks))
}

async fn roundtrip(r: &Repository, n: usize) {
    let (data, stream) = body(n);
    let opts = ObjectOptions {
        content_type: Some("application/octet-stream".into()),
        ..ObjectOptions::default()
    };
    let e = r
        .put_stream("main", &format!("big-{n}"), stream, &opts)
        .await
        .unwrap();
    assert_eq!(e.size, n as u64);
    assert_eq!(e.checksum, blake3::hash(&data).to_hex().to_string());
    let (entry, s) = r
        .read_stream("main", &format!("big-{n}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry, e);
    let back: Vec<u8> = s.map_ok(|b| b.to_vec()).try_concat().await.unwrap();
    assert!(back == data, "bytes differ for size {n}");
}

#[tokio::test]
async fn streams_small_and_multipart_in_memory() {
    let r = repo_on(Arc::new(InMemory::new())).await;
    for n in [0, 1, 3 << 20, 20 << 20] {
        roundtrip(&r, n).await;
    }
}

#[tokio::test]
async fn streams_multipart_on_local_store() {
    let dir = tempfile::tempdir().unwrap();
    let r = repo_on(LocalStore::arc(dir.path()).unwrap()).await;
    roundtrip(&r, 20 << 20).await;
    r.commit("main", "big", BTreeMap::new()).await.unwrap();
    assert_eq!(r.list("main", "big-").await.unwrap().len(), 1);
}

#[tokio::test]
async fn failing_stream_is_reported_and_stages_nothing() {
    let r = repo_on(Arc::new(InMemory::new())).await;
    let chunks: Vec<std::io::Result<Bytes>> = (0..12)
        .map(|_| Ok(Bytes::from(vec![1u8; 1 << 20])))
        .chain(std::iter::once(Err(std::io::Error::other(
            "client went away",
        ))))
        .collect();
    let err = r
        .put_stream(
            "main",
            "broken",
            futures::stream::iter(chunks).boxed(),
            &ObjectOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err}");
    assert_eq!(r.uncommitted("main").await.unwrap(), vec![]);
}

#[tokio::test]
async fn protected_branch_rejects_stream_before_upload() {
    let r = repo_on(Arc::new(InMemory::new())).await;
    r.set_protected_branches(vec!["main".into()]).await.unwrap();
    let (_, s) = body(1 << 20);
    let before = r.store().stats();
    let err = r
        .put_stream("main", "x", s, &ObjectOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::BranchProtected(_)));
    assert_eq!((r.store().stats() - before).puts, 0, "nothing uploaded");
}

#[tokio::test]
async fn delete_tag_and_destroy() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = repo_on(store.clone()).await;
    r.put("main", "a", Bytes::from_static(b"1")).await.unwrap();
    r.commit("main", "c", BTreeMap::new()).await.unwrap();
    r.create_tag("v1", "main").await.unwrap();
    r.delete_tag("v1").await.unwrap();
    assert!(matches!(
        r.delete_tag("v1").await.unwrap_err(),
        Error::NotFound(_)
    ));
    r.ensure_exists().await.unwrap();

    let other = Repository::create(
        store.clone(),
        "other",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    assert!(r.destroy().await.unwrap() > 0);
    assert!(matches!(
        r.ensure_exists().await.unwrap_err(),
        Error::NotFound(_)
    ));
    assert!(matches!(
        Repository::open(store.clone(), "r", RepoOptions::default())
            .await
            .unwrap_err(),
        Error::NotFound(_)
    ));
    // Same name can be created again; neighbours are untouched.
    Repository::create(
        store,
        "r",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    other.ensure_exists().await.unwrap();
}

#[tokio::test]
async fn caller_supplied_entries_cannot_point_at_metadata() {
    let r = repo_on(Arc::new(InMemory::new())).await;
    let good = r.upload(Bytes::from_static(b"ok")).await.unwrap();
    for bad in [
        "_ledge/repo.json",
        "data/../_ledge/repo.json",
        "data/xx",
        "data/abc/def",
        "../x",
        "data/0a/b/c",
    ] {
        let mut e = good.clone();
        e.address = bad.into();
        let changes = BTreeMap::from([("p".to_string(), Some(e.clone()))]);
        assert!(
            matches!(
                r.commit_changes(
                    "main",
                    changes,
                    ledge_rs_core::ExpectedHead::Any,
                    "m",
                    BTreeMap::new()
                )
                .await
                .unwrap_err(),
                Error::Invalid { .. }
            ),
            "{bad} accepted by commit_changes"
        );
        assert!(
            matches!(
                r.put_entry("main", "p", e).await.unwrap_err(),
                Error::Invalid { .. }
            ),
            "{bad} accepted by put_entry"
        );
    }
    let changes = BTreeMap::from([("p".to_string(), Some(good))]);
    r.commit_changes(
        "main",
        changes,
        ledge_rs_core::ExpectedHead::Any,
        "m",
        BTreeMap::new(),
    )
    .await
    .unwrap();
}

/// Ranged reads (#118): only the requested bytes are fetched, on the local
/// store (the CAS) and in memory, staged and committed.
#[tokio::test]
async fn ranged_reads_fetch_only_the_range() {
    use ledge_rs_core::ByteRange::{Bounded, From, Suffix};
    let dir = tempfile::tempdir().unwrap();
    let local: Arc<dyn ObjectStore> = Arc::new(LocalStore::new(dir.path()).unwrap());
    for store in [local, Arc::new(InMemory::new()) as Arc<dyn ObjectStore>] {
        let r = repo_on(store).await;
        let (data, stream) = body(3 << 20);
        r.put_stream("main", "big.bin", stream, &ObjectOptions::default())
            .await
            .unwrap();
        let get = |range| {
            let r = &r;
            async move { r.get_range("main", "big.bin", range).await }
        };
        // staged
        assert_eq!(
            get(Bounded { start: 10, end: 20 }).await.unwrap().unwrap(),
            data[10..20]
        );
        r.commit("main", "big", BTreeMap::new()).await.unwrap();
        let before = r.store().stats().bytes_read;
        let tail = get(Suffix(5)).await.unwrap().unwrap();
        assert_eq!(tail, data[data.len() - 5..]);
        let read = r.store().stats().bytes_read - before;
        assert!(
            read < 1024,
            "read {read} bytes of metadata and data for a 5-byte range"
        );
        assert_eq!(
            get(From((3 << 20) - 3)).await.unwrap().unwrap(),
            data[(3 << 20) - 3..]
        );
        // the end is clamped; ranges past the end are not satisfiable
        assert_eq!(
            get(Bounded {
                start: (3 << 20) - 2,
                end: u64::MAX
            })
            .await
            .unwrap()
            .unwrap(),
            data[(3 << 20) - 2..]
        );
        assert!(matches!(
            get(From(3 << 20)).await.unwrap_err(),
            Error::RangeNotSatisfiable { size } if size == 3 << 20
        ));
        assert!(matches!(
            get(Bounded { start: 5, end: 5 }).await.unwrap_err(),
            Error::Invalid { .. }
        ));
        // a missing object is None; a missing ref is an error
        assert_eq!(r.get_range("main", "nope", From(0)).await.unwrap(), None);
        assert!(matches!(
            r.get_range("nope", "big.bin", From(0)).await.unwrap_err(),
            Error::NotFound(_)
        ));
    }
}
