//! `LocalStore`: compare-and-swap on a local directory.

use std::collections::{BTreeMap, HashSet};

use bytes::Bytes;
use ledge_rs_core::{Error, LocalStore, MergeOptions, RepoOptions, Repository, Store, TreeConfig};

#[tokio::test]
async fn cas_semantics_match_s3() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::new(LocalStore::arc(dir.path()).unwrap(), "ns");
    assert!(
        s.put_if_absent("k", Bytes::from_static(b"1"))
            .await
            .unwrap()
    );
    assert!(
        !s.put_if_absent("k", Bytes::from_static(b"2"))
            .await
            .unwrap(),
        "create-only on existing"
    );
    let (_, v1) = s.get("k").await.unwrap().unwrap();
    let v2 = s
        .put_if_match("k", Bytes::from_static(b"3"), &v1)
        .await
        .unwrap()
        .expect("current etag");
    assert!(
        s.put_if_match("k", Bytes::from_static(b"4"), &v1)
            .await
            .unwrap()
            .is_none(),
        "stale etag"
    );
    assert!(
        s.put_if_match("missing", Bytes::from_static(b"x"), &v2)
            .await
            .unwrap()
            .is_none(),
        "missing key"
    );
    assert_eq!(&s.get("k").await.unwrap().unwrap().0[..], b"3");
}

/// 32 concurrent CAS writers from the same version: exactly one wins, every trial.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn cas_race_has_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::new(LocalStore::arc(dir.path()).unwrap(), "");
    s.put("ref", Bytes::from_static(b"0")).await.unwrap();
    for trial in 0..10 {
        let (_, v) = s.get("ref").await.unwrap().unwrap();
        let wins = futures::future::join_all((0..32).map(|i| {
            let (s, v) = (s.clone(), v.clone());
            async move {
                s.put_if_match("ref", Bytes::from(format!("{trial}-{i}")), &v)
                    .await
                    .unwrap()
                    .is_some()
            }
        }))
        .await
        .into_iter()
        .filter(|w| *w)
        .count();
        assert_eq!(wins, 1, "trial {trial}");
    }
}

/// Full repository flow on disk, reopened from a second handle (as another process would).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn repository_on_disk_with_concurrent_commits() {
    let dir = tempfile::tempdir().unwrap();
    let r = Repository::create(
        LocalStore::arc(dir.path()).unwrap(),
        "repo",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    let r2 = Repository::open(
        LocalStore::arc(dir.path()).unwrap(),
        "repo",
        RepoOptions::default(),
    )
    .await
    .unwrap();

    let writers: Vec<_> = (0..8)
        .map(|w| {
            let r = if w % 2 == 0 { r.clone() } else { r2.clone() };
            tokio::spawn(async move {
                for i in 0..20 {
                    r.put("main", &format!("w{w}/f{i:02}"), Bytes::from_static(b"x"))
                        .await
                        .unwrap();
                }
            })
        })
        .collect();
    let committers: Vec<_> = [r.clone(), r2.clone()]
        .into_iter()
        .map(|r| {
            tokio::spawn(async move {
                for _ in 0..10 {
                    // ConcurrentUpdate is a documented, retryable outcome under
                    // contention; the property under test is that nothing is lost.
                    match r.commit("main", "c", BTreeMap::new()).await {
                        Ok(_) | Err(Error::NoChanges(_) | Error::ConcurrentUpdate(_)) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
            })
        })
        .collect();
    for h in writers.into_iter().chain(committers) {
        h.await.unwrap();
    }
    let _ = r.commit("main", "final", BTreeMap::new()).await;
    let paths: HashSet<_> = r2
        .list("main", "")
        .await
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert_eq!(paths.len(), 160, "no acknowledged write lost");

    r.create_branch("run", "main").await.unwrap();
    r.put("run", "out", Bytes::from_static(b"y")).await.unwrap();
    r.commit("run", "out", BTreeMap::new()).await.unwrap();
    r2.merge("run", "main", &MergeOptions::default())
        .await
        .unwrap();
    assert_eq!(
        r.get("main", "out").await.unwrap().as_deref(),
        Some(&b"y"[..])
    );
}

/// The methods `LocalStore` passes through to the filesystem store (#348):
/// ranges, listings, copy, rename, delete and multipart, plus its name.
#[tokio::test]
async fn pass_through_operations() {
    use futures::TryStreamExt;
    use object_store::path::Path;
    use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

    let dir = tempfile::tempdir().unwrap();
    let s = LocalStore::new(dir.path()).unwrap();
    assert!(s.to_string().starts_with("LocalStore("), "{s}");
    let p = |k: &str| Path::from(k);
    s.put(&p("a/one"), PutPayload::from_static(b"0123456789"))
        .await
        .unwrap();
    s.put(&p("a/b/two"), PutPayload::from_static(b"2"))
        .await
        .unwrap();

    let ranges = s.get_ranges(&p("a/one"), &[0..2, 5..8]).await.unwrap();
    assert_eq!(
        ranges,
        [Bytes::from_static(b"01"), Bytes::from_static(b"567")]
    );

    let level = s.list_with_delimiter(Some(&p("a"))).await.unwrap();
    assert_eq!(level.objects.len(), 1);
    assert_eq!(level.common_prefixes, [p("a/b")]);
    let after: Vec<_> = s
        .list_with_offset(Some(&p("a")), &p("a/b/two"))
        .map_ok(|m| m.location.to_string())
        .try_collect()
        .await
        .unwrap();
    assert_eq!(after, ["a/one"]);

    s.copy(&p("a/one"), &p("c/copy")).await.unwrap();
    s.rename(&p("c/copy"), &p("c/moved")).await.unwrap();
    assert!(s.head(&p("c/copy")).await.is_err());
    assert_eq!(
        s.get(&p("c/moved")).await.unwrap().bytes().await.unwrap(),
        Bytes::from_static(b"0123456789")
    );
    s.delete(&p("c/moved")).await.unwrap();
    assert!(matches!(
        s.head(&p("c/moved")).await,
        Err(object_store::Error::NotFound { .. })
    ));

    let mut up = s.put_multipart(&p("m/big")).await.unwrap();
    up.put_part(PutPayload::from(vec![1u8; 1024]))
        .await
        .unwrap();
    up.complete().await.unwrap();
    assert_eq!(s.head(&p("m/big")).await.unwrap().size, 1024);
}

/// A conditional update of a key that doesn't exist is a failed
/// precondition, as on S3, not a "not found" (#348).
#[tokio::test]
async fn update_of_a_missing_key_is_a_failed_precondition() {
    use object_store::path::Path;
    use object_store::{ObjectStore, PutMode, PutOptions, PutPayload, UpdateVersion};

    let dir = tempfile::tempdir().unwrap();
    let s = LocalStore::new(dir.path()).unwrap();
    let err = s
        .put_opts(
            &Path::from("missing"),
            PutPayload::from_static(b"x"),
            PutOptions {
                mode: PutMode::Update(UpdateVersion {
                    e_tag: Some("\"v1\"".into()),
                    version: None,
                }),
                ..PutOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, object_store::Error::Precondition { .. }),
        "{err:?}"
    );
}
