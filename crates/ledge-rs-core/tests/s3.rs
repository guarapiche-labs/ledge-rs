//! End-to-end tests against a real S3 API (RustFS in CI).
//!
//! Skipped unless `S3_ENDPOINT` is set. CI starts RustFS and sets:
//! `S3_ENDPOINT`, `S3_BUCKET`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`.
#![cfg(feature = "s3")]

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use ledge_rs_core::{Error, MergeOptions, RepoOptions, Repository, TreeConfig};
use object_store::aws::AmazonS3Builder;

async fn repo(name: &str) -> Option<Repository> {
    let endpoint = std::env::var("S3_ENDPOINT").ok()?;
    let var = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
    let store = AmazonS3Builder::new()
        .with_endpoint(endpoint)
        .with_allow_http(true)
        .with_bucket_name(var("S3_BUCKET", "ledge-test"))
        .with_region(var("AWS_REGION", "us-east-1"))
        .with_access_key_id(var("AWS_ACCESS_KEY_ID", "admin"))
        .with_secret_access_key(var("AWS_SECRET_ACCESS_KEY", "adminadmin"))
        .build()
        .unwrap();
    let root = format!("it/{name}-{}", ulid::Ulid::new().to_string().to_lowercase());
    let r = Repository::create(
        Arc::new(store),
        &root,
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    // The race test writes to main directly.
    r.set_protected_branches(vec![]).await.unwrap();
    Some(r)
}

/// Milestone 1 flow: failed run leaves main unchanged; successful run lands as one commit.
#[tokio::test]
async fn run_branch_flow() {
    let Some(r) = repo("flow").await else {
        eprintln!("S3_ENDPOINT not set; skipping");
        return;
    };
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
    r.commit_changes("run-ok", changes, "outputs", BTreeMap::new())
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_merges_and_staging_race() {
    let Some(r) = repo("race").await else {
        eprintln!("S3_ENDPOINT not set; skipping");
        return;
    };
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
