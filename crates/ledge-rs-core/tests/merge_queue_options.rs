//! #371: the merge queue's limits are checked where they are configured. A
//! batch of 0 merges used to leave every merge into the branch waiting forever.

use std::sync::Arc;
use std::time::Duration;

use ledge_rs_core::{Error, MergeQueueOptions, RepoOptions, Repository, TreeConfig};
use object_store::ObjectStore;
use object_store::memory::InMemory;

/// A limit's name, and how to set it to zero.
type Case = (&'static str, fn(&mut MergeQueueOptions));

fn with(f: impl FnOnce(&mut MergeQueueOptions)) -> RepoOptions {
    let mut merge_queue = MergeQueueOptions::default();
    f(&mut merge_queue);
    RepoOptions {
        merge_queue,
        ..RepoOptions::default()
    }
}

fn refused(e: Error, limit: &str) {
    match e {
        Error::Invalid { what, .. } => assert!(what.contains(limit), "{what}"),
        other => panic!("expected invalid {limit}, got {other:?}"),
    }
}

#[tokio::test]
async fn every_limit_must_be_at_least_one() {
    let cases: [Case; 5] = [
        ("max_waiting", |o| o.max_waiting = 0),
        ("max_waiting_paths", |o| o.max_waiting_paths = 0),
        ("batch_max_merges", |o| o.batch_max_merges = 0),
        ("batch_max_paths", |o| o.batch_max_paths = 0),
        ("max_wait", |o| o.max_wait = Duration::ZERO),
    ];
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    Repository::create(
        store.clone(),
        "ok",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    for (limit, set) in cases {
        let mut o = MergeQueueOptions::default();
        set(&mut o);
        refused(o.validate().unwrap_err(), limit);
        refused(
            Repository::create(
                store.clone(),
                limit,
                "main",
                TreeConfig::default(),
                with(set),
            )
            .await
            .unwrap_err(),
            limit,
        );
        refused(
            Repository::open(store.clone(), "ok", with(set))
                .await
                .unwrap_err(),
            limit,
        );
    }
    // Nothing was created by the refused calls.
    for (limit, _) in cases {
        assert!(matches!(
            Repository::open(store.clone(), limit, RepoOptions::default()).await,
            Err(Error::NotFound(_))
        ));
    }
    assert!(MergeQueueOptions::default().validate().is_ok());
    let one = MergeQueueOptions {
        max_waiting: 1,
        max_waiting_paths: 1,
        max_wait: Duration::from_millis(1),
        batch_max_merges: 1,
        batch_max_paths: 1,
    };
    assert!(one.validate().is_ok());
}
