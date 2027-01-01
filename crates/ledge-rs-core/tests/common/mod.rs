//! The object-store integration suite, shared by `s3.rs` (RustFS) and
//! `azure.rs` (Azurite): every backend must pass the same tests.
#![allow(dead_code)] // each test binary uses the whole suite, but rustc checks them one by one

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use futures::StreamExt;
use ledge_rs_core::{
    Error, MergeOptions, ObjectOptions, RepoOptions, Repository, Store, TreeConfig,
};
use object_store::ObjectStore;

/// A fresh repository under a unique prefix, with no protected branches
/// (the race test writes to `main` directly).
pub(crate) async fn repo(store: Arc<dyn ObjectStore>, name: &str) -> Repository {
    let r = Repository::create(
        store,
        &unique(name),
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

pub(crate) fn unique(name: &str) -> String {
    format!(
        "it/{name}-{}",
        ulid::Ulid::generate().to_string().to_lowercase()
    )
}

/// ADR 0004's guarantees, through ledge's own `Store` (the error mapping
/// matters as much as the HTTP status): create-only and compare-and-swap,
/// single-threaded and under contention.
pub(crate) async fn conditional_writes(store: Arc<dyn ObjectStore>) {
    let s = Store::new(store, unique("cw"));
    let b = |x: &str| Bytes::from(x.to_owned());

    assert!(
        s.put_if_absent("ref", b("1")).await.unwrap(),
        "create, new key"
    );
    assert!(
        !s.put_if_absent("ref", b("2")).await.unwrap(),
        "create, existing key"
    );
    let (got, v1) = s.get("ref").await.unwrap().unwrap();
    assert_eq!(got, b("1"));
    let v2 = s.put_if_match("ref", b("3"), &v1).await.unwrap();
    assert!(v2.is_some(), "CAS with the current version");
    assert!(
        s.put_if_match("ref", b("4"), &v1).await.unwrap().is_none(),
        "CAS with a stale version"
    );
    assert_eq!(s.get("ref").await.unwrap().unwrap().0, b("3"));

    for trial in 0..3 {
        let (_, v) = s.get("ref").await.unwrap().unwrap();
        let wins = futures::future::join_all((0..16).map(|i| {
            let (s, v) = (s.clone(), v.clone());
            async move {
                s.put_if_match("ref", b(&format!("{trial}-{i}")), &v)
                    .await
                    .unwrap()
                    .is_some()
            }
        }))
        .await;
        assert_eq!(wins.iter().filter(|w| **w).count(), 1, "CAS race {trial}");

        let key = format!("create-race-{trial}");
        let wins = futures::future::join_all((0..16).map(|i| {
            let (s, key) = (s.clone(), key.clone());
            async move { s.put_if_absent(&key, b(&i.to_string())).await.unwrap() }
        }))
        .await;
        assert_eq!(
            wins.iter().filter(|w| **w).count(),
            1,
            "create race {trial}"
        );
    }
}

/// A file above the single-PUT limit goes through multipart (blocks on Azure)
/// and reads back intact.
pub(crate) async fn large_stream_roundtrip(r: Repository) {
    let chunk = Bytes::from((0..=255u8).cycle().take(1 << 20).collect::<Vec<_>>());
    let n: u64 = 12; // 12 MiB > 8 MiB
    let body = futures::stream::iter((0..n).map(|_| Ok(chunk.clone())));
    let entry = r
        .put_stream("main", "big/blob.bin", body, &ObjectOptions::default())
        .await
        .unwrap();
    assert_eq!(entry.size, n * chunk.len() as u64);
    r.commit("main", "big", BTreeMap::new()).await.unwrap();
    let (_, mut stream) = r
        .read_stream("main", "big/blob.bin")
        .await
        .unwrap()
        .unwrap();
    let mut hasher = blake3::Hasher::new();
    let mut size = 0u64;
    while let Some(c) = stream.next().await {
        let c = c.unwrap();
        size += c.len() as u64;
        hasher.update(&c);
    }
    assert_eq!(size, entry.size);
    assert_eq!(hasher.finalize().to_hex().to_string(), entry.checksum);
}

/// Milestone 1 flow: failed run leaves main unchanged; successful run lands as one commit.
pub(crate) async fn run_branch_flow(r: Repository) {
    let main_before = r.resolve("main").await.unwrap();

    // failed run: writes, never merged
    r.create_branch("run-failed", "main").await.unwrap();
    r.put("run-failed", "out/x.parquet", Bytes::from_static(b"bad"))
        .await
        .unwrap();
    r.commit("run-failed", "partial", BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(r.resolve("main").await.unwrap(), main_before);

    // successful run: direct batch commit, then merge
    r.create_branch("run-ok", "main").await.unwrap();
    let mut changes = BTreeMap::new();
    for i in 0..200 {
        changes.insert(
            format!("out/part-{i:03}.parquet"),
            Some(r.upload(Bytes::from(vec![1u8; 512])).await.unwrap()),
        );
    }
    r.commit_changes(
        "run-ok",
        changes,
        ledge_rs_core::ExpectedHead::Any,
        "outputs",
        BTreeMap::new(),
    )
    .await
    .unwrap();
    let before = r.log("main", 100).await.unwrap().len();
    r.merge("run-ok", "main", &MergeOptions::default())
        .await
        .unwrap();
    assert_eq!(r.log("main", 100).await.unwrap().len(), before + 1);
    assert_eq!(r.list("main", "out/").await.unwrap().len(), 200);
    assert_eq!(r.get("main", "out/x.parquet").await.unwrap(), None);
}

/// Merges race on `main`, and writers race with committers.
pub(crate) async fn concurrent_merges_and_staging_race(r: Repository) {
    // 8 runs merge into main at once
    for b in 0..8 {
        let name = format!("run-{b}");
        r.create_branch(&name, "main").await.unwrap();
        r.put(&name, &format!("{name}/out"), Bytes::from_static(b"y"))
            .await
            .unwrap();
        r.commit(&name, "out", BTreeMap::new()).await.unwrap();
    }
    let results = futures::future::join_all((0..8).map(|b| {
        let r = r.clone();
        async move {
            r.merge(&format!("run-{b}"), "main", &MergeOptions::default())
                .await
        }
    }))
    .await;
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(r.list("main", "run-").await.unwrap().len(), 8);

    // writers vs committers: no acknowledged write may be lost
    let done = Arc::new(AtomicBool::new(false));
    let committers: Vec<_> = (0..2)
        .map(|_| {
            let (r, done) = (r.clone(), done.clone());
            tokio::spawn(async move {
                while !done.load(Ordering::Relaxed) {
                    match r.commit("main", "periodic", BTreeMap::new()).await {
                        Ok(_) | Err(Error::NoChanges(_) | Error::ConcurrentUpdate(_)) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
            })
        })
        .collect();
    let writers: Vec<_> = (0..8)
        .map(|w| {
            let r = r.clone();
            tokio::spawn(async move {
                let mut acked = Vec::new();
                for i in 0..25 {
                    let p = format!("w{w}/f{i:02}");
                    r.put("main", &p, Bytes::from(p.clone())).await.unwrap();
                    acked.push(p);
                }
                acked
            })
        })
        .collect();
    let mut acked = Vec::new();
    for w in writers {
        acked.extend(w.await.unwrap());
    }
    done.store(true, Ordering::Relaxed);
    for c in committers {
        c.await.unwrap();
    }
    let present: HashSet<String> = r
        .list("main", "w")
        .await
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    let lost: Vec<_> = acked.iter().filter(|p| !present.contains(*p)).collect();
    assert!(lost.is_empty(), "lost acknowledged writes: {lost:?}");
}
