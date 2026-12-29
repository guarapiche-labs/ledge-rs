//! Garbage collection: deletes only unreachable data and dead staging tokens.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_core::{Error, GcOptions, RepoOptions, Repository, ResetScope, TreeConfig};
use object_store::memory::InMemory;

async fn repo() -> Repository {
    let r = Repository::create(
        Arc::new(InMemory::new()),
        "",
        "main",
        TreeConfig::default(),
        RepoOptions {
            // These tests are about what gc collects once nothing keeps a
            // deleted branch (design 0024 is tested in recovery.rs).
            recovery_window_days: Some(0),
            ..RepoOptions::default()
        },
    )
    .await
    .unwrap();
    // Tests write to main directly; protection has its own tests.
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

fn now() -> GcOptions {
    GcOptions {
        grace: Duration::ZERO,
        dry_run: false,
    }
}

/// Every path of every commit reachable from every branch/tag must still be readable.
async fn assert_history_intact(r: &Repository) {
    let mut refs = r.branches().await.unwrap();
    refs.extend(r.tags().await.unwrap().into_iter().map(|(n, _)| n));
    for reference in refs {
        for (id, _) in r.log(&reference, 10_000).await.unwrap() {
            for (path, _) in r.list(&id.to_string(), "").await.unwrap() {
                assert!(
                    r.get(&id.to_string(), &path).await.unwrap().is_some(),
                    "{id}:{path} lost"
                );
            }
        }
        for (path, _) in r.list(&reference, "").await.unwrap() {
            assert!(
                r.get(&reference, &path).await.unwrap().is_some(),
                "{reference}:{path} lost"
            );
        }
    }
}

#[tokio::test]
async fn deleted_branch_data_is_collected_history_is_kept() {
    let r = repo().await;
    r.put("main", "a", Bytes::from_static(b"v1")).await.unwrap();
    r.commit("main", "v1", BTreeMap::new()).await.unwrap();
    r.put("main", "a", Bytes::from_static(b"v2")).await.unwrap(); // v1 stays reachable via history
    r.commit("main", "v2", BTreeMap::new()).await.unwrap();
    r.create_branch("tmp", "main").await.unwrap();
    for i in 0..5 {
        r.put("tmp", &format!("scratch/{i}"), Bytes::from(vec![0u8; 100]))
            .await
            .unwrap();
    }
    r.commit("tmp", "scratch", BTreeMap::new()).await.unwrap();
    r.delete_branch("tmp").await.unwrap();

    let dry = r
        .gc(GcOptions {
            dry_run: true,
            ..now()
        })
        .await
        .unwrap();
    assert_eq!(dry.data_deleted, 5);
    assert_eq!(dry.data_bytes_deleted, 500);
    let report = r.gc(now()).await.unwrap();
    assert_eq!(report.data_deleted, 5, "{report:?}");
    assert_eq!(report.live_data, 2, "a@v1 and a@v2");
    assert_history_intact(&r).await;
    assert_eq!(r.gc(now()).await.unwrap().data_deleted, 0, "idempotent");
}

#[tokio::test]
async fn reset_staging_and_dead_tokens_are_collected() {
    let r = repo().await;
    r.put("main", "keep", Bytes::from_static(b"k"))
        .await
        .unwrap();
    r.commit("main", "c", BTreeMap::new()).await.unwrap(); // leaves one committed (dead) token
    r.put("main", "drop1", Bytes::from_static(b"x"))
        .await
        .unwrap();
    r.put("main", "drop2", Bytes::from_static(b"x"))
        .await
        .unwrap();
    r.reset("main", ResetScope::All).await.unwrap(); // another dead token
    r.put("main", "staged", Bytes::from_static(b"s"))
        .await
        .unwrap(); // live token

    let report = r.gc(now()).await.unwrap();
    assert_eq!(report.tokens_deleted, 2, "{report:?}");
    assert_eq!(report.records_deleted, 3);
    assert_eq!(report.data_deleted, 2, "drop1, drop2");
    assert_eq!(
        r.get("main", "staged").await.unwrap().as_deref(),
        Some(&b"s"[..])
    );
    assert_eq!(r.uncommitted("main").await.unwrap().len(), 1);
    assert_history_intact(&r).await;
}

#[tokio::test]
async fn grace_period_protects_recent_uploads() {
    let r = repo().await;
    let pending = r
        .upload(Bytes::from_static(b"not committed yet"))
        .await
        .unwrap();
    let report = r
        .gc(GcOptions {
            grace: Duration::from_secs(3600),
            dry_run: false,
        })
        .await
        .unwrap();
    assert_eq!((report.data_deleted, report.data_kept_young), (0, 1));
    // ...so a later commit of it still works.
    r.commit_changes(
        "main",
        BTreeMap::from([("late".to_string(), Some(pending))]),
        "late",
        BTreeMap::new(),
    )
    .await
    .unwrap();
    assert!(r.get("main", "late").await.unwrap().is_some());
}

/// GC running alongside writers and committers never deletes live data
/// (operations here finish well within the grace period).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn gc_concurrent_with_writers_and_commits() {
    let r = repo().await;
    // Old garbage first.
    r.create_branch("junk", "main").await.unwrap();
    for i in 0..20 {
        r.put("junk", &format!("j{i}"), Bytes::from_static(b"j"))
            .await
            .unwrap();
    }
    r.commit("junk", "junk", BTreeMap::new()).await.unwrap();
    r.delete_branch("junk").await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let opts = GcOptions {
        grace: Duration::from_millis(300),
        dry_run: false,
    };

    let writers: Vec<_> = (0..4)
        .map(|w| {
            let r = r.clone();
            tokio::spawn(async move {
                for i in 0..30 {
                    r.put("main", &format!("w{w}/{i}"), Bytes::from_static(b"x"))
                        .await
                        .unwrap();
                    if i % 10 == 9 {
                        match r.commit("main", "c", BTreeMap::new()).await {
                            Ok(_) | Err(Error::NoChanges(_)) => {}
                            Err(e) => panic!("{e}"),
                        }
                    }
                }
            })
        })
        .collect();
    let gcs: Vec<_> = (0..3)
        .map(|_| {
            let r = r.clone();
            tokio::spawn(async move { r.gc(opts).await.unwrap() })
        })
        .collect();
    for w in writers {
        w.await.unwrap();
    }
    let mut deleted = 0;
    for g in gcs {
        deleted += g.await.unwrap().data_deleted;
    }
    assert!(deleted >= 20, "the old junk was collected ({deleted})");
    let _ = r.commit("main", "final", BTreeMap::new()).await;
    assert_eq!(r.list("main", "w").await.unwrap().len(), 120);
    assert_history_intact(&r).await;
}

/// A token can be old yet alive (idle branch). Its grace period starts when
/// it dies (is committed), not when it was created.
#[tokio::test]
async fn token_grace_counts_from_death_not_birth() {
    let r = repo().await;
    r.put("main", "a", Bytes::from_static(b"1")).await.unwrap(); // token born now...
    tokio::time::sleep(Duration::from_millis(400)).await; // ...and ages while alive
    let grace = GcOptions {
        grace: Duration::from_millis(300),
        dry_run: false,
    };
    assert_eq!(r.gc(grace).await.unwrap().tokens_deleted, 0, "alive");
    r.commit("main", "c", BTreeMap::new()).await.unwrap(); // the token dies now
    assert_eq!(
        r.gc(grace).await.unwrap().tokens_deleted,
        0,
        "just died: within grace"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        r.gc(grace).await.unwrap().tokens_deleted,
        1,
        "dead for longer than grace"
    );
    assert_history_intact(&r).await;
}

/// GC with zero grace never deletes `_ledge/audit/` batches or `streams.json`
/// (#153, design 0012), even if a repository shares the same storage root.
#[tokio::test]
async fn gc_never_touches_audit_log_objects() {
    use ledge_rs_core::{
        AuditKey, AuditWriter, Catalog, RepoOptions, Store, TreeConfig, verify_audit_log,
    };
    use std::sync::Arc;

    let raw: Arc<dyn object_store::ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let root = Store::new(raw.clone(), "lake");
    let key = AuditKey::new(&"a".repeat(32), None).unwrap();
    let writer = AuditWriter::new(root.clone(), key.clone(), Some("pod-1".into()));
    writer.push_line(r#"{"v":1,"kind":"ref","time":1000,"repo":"sales","op":"commit"}"#.into());
    let written = writer.flush().await.unwrap();
    assert_eq!(written.len(), 1);

    // 1. Catalog repository under `lake/repos/sales`.
    let catalog = Catalog::new(raw.clone(), "lake");
    let sales = catalog.create("sales", "main").await.unwrap();
    sales.set_protected_branches(vec![]).await.unwrap();
    sales
        .put("main", "dead", Bytes::from_static(b"garbage"))
        .await
        .unwrap();
    sales
        .reset("main", ledge_rs_core::ResetScope::All)
        .await
        .unwrap();
    let rep = sales
        .gc(GcOptions {
            grace: Duration::ZERO,
            dry_run: false,
        })
        .await
        .unwrap();
    assert_eq!(rep.data_deleted, 1);

    // 2. Embedded repository opened directly at `lake` itself (sharing `_ledge/`).
    let embedded = Repository::create(
        raw,
        "lake",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    embedded.set_protected_branches(vec![]).await.unwrap();
    embedded
        .put("main", "dead2", Bytes::from_static(b"garbage2"))
        .await
        .unwrap();
    embedded
        .reset("main", ledge_rs_core::ResetScope::All)
        .await
        .unwrap();
    let rep2 = embedded
        .gc(GcOptions {
            grace: Duration::ZERO,
            dry_run: false,
        })
        .await
        .unwrap();
    assert_eq!(rep2.data_deleted, 1);

    let verify = verify_audit_log(&root, &key).await.unwrap();
    assert!(verify.is_clean(), "{:?}", verify.problems);
    assert_eq!(verify.batches, 1);
}
