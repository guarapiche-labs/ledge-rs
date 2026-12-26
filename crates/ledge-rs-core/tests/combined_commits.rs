//! Combined commits are reported, never silent (design 0018, #268): when
//! another commit publishes changes staged before ours, `commit` says so.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ledge_rs_core::{Catalog, Error, RefEvent, RefObserver, Repository};
use object_store::memory::InMemory;

#[derive(Debug, Default)]
struct Recorder(Mutex<Vec<RefEvent>>);

impl RefObserver for Recorder {
    fn ref_moved(&self, event: &RefEvent) {
        self.0.lock().unwrap().push(event.clone());
    }
}

async fn repo() -> (Repository, Arc<Recorder>) {
    let rec = Arc::new(Recorder::default());
    let catalog = Catalog::new(Arc::new(InMemory::new()), "").with_observer(rec.clone(), 100);
    let r = catalog.create("lake", "main").await.unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    rec.0.lock().unwrap().clear();
    (r, rec)
}

#[tokio::test]
async fn solo_and_sequential_commits_are_not_combined() {
    let (r, rec) = repo().await;
    r.put("main", "a", Bytes::from("1")).await.unwrap();
    let one = r.commit("main", "one", BTreeMap::new()).await.unwrap();
    r.put("main", "b", Bytes::from("2")).await.unwrap();
    let two = r.commit("main", "two", BTreeMap::new()).await.unwrap();
    assert!(!one.combined && !two.combined);
    assert_eq!(r.resolve("main").await.unwrap(), two.id);
    // Nothing staged is still `no-changes`, not a combined success.
    assert!(matches!(
        r.commit("main", "none", BTreeMap::new()).await.unwrap_err(),
        Error::NoChanges(_)
    ));
    let ops: Vec<_> = rec.0.lock().unwrap().iter().map(|e| e.op).collect();
    assert_eq!(ops, ["commit", "commit"], "no commit-combined event");
}

/// The review's F5: concurrent committers of one branch. Every writer stages
/// its file first (so all writes share a staging token), then all commit at
/// once. Before design 0018, a writer whose changes another commit published
/// returned the head silently, or failed with `no-changes` although its
/// writes were committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_commits_report_combining_never_silently() {
    let mut combined_seen = 0;
    for seed in 0..6u64 {
        let (r, rec) = repo().await;
        let n = 6 + usize::try_from(seed % 3).unwrap() * 2;
        for i in 0..n {
            r.put("main", &format!("w{i}"), Bytes::from(format!("{seed}-{i}")))
                .await
                .unwrap();
        }
        let barrier = Arc::new(tokio::sync::Barrier::new(n));
        let tasks: Vec<_> = (0..n)
            .map(|i| {
                let (r, barrier) = (r.clone(), barrier.clone());
                tokio::spawn(async move {
                    barrier.wait().await;
                    let res = r.commit("main", &format!("msg {i}"), BTreeMap::new()).await;
                    (i, res)
                })
            })
            .collect();
        let mut results = Vec::new();
        let mut late = 0;
        for t in tasks {
            match t.await.unwrap() {
                (i, Ok(c)) => results.push((i, c)),
                // Sealed after another commit had already published everything
                // staged: nothing of this call's was left (design 0018,
                // "Precision"). Its writes are on main, checked below.
                (_, Err(Error::NoChanges(_))) => late += 1,
                (i, Err(e)) => panic!("seed {seed}: writer {i}: {e}"),
            }
        }
        let head = r.resolve("main").await.unwrap();
        let log = r.log("main", 1000).await.unwrap();
        let ids: Vec<_> = log.iter().map(|(id, _)| *id).collect();
        for (i, c) in &results {
            // Every call's commit holds its changes: it's on the branch.
            assert!(
                ids.contains(&c.id),
                "seed {seed}: writer {i}: {} not on main",
                c.id
            );
            // Never silent: a success that isn't combined is the caller's
            // own commit, with its own message.
            if !c.combined {
                let own = &log.iter().find(|(id, _)| id == &c.id).unwrap().1;
                assert_eq!(own.message, format!("msg {i}"), "seed {seed}: writer {i}");
            }
        }
        assert!(results.iter().any(|(_, c)| !c.combined), "seed {seed}");
        assert!(late < n, "seed {seed}");
        // No change is lost.
        for i in 0..n {
            assert_eq!(
                r.get("main", &format!("w{i}")).await.unwrap(),
                Some(Bytes::from(format!("{seed}-{i}"))),
                "seed {seed}"
            );
        }
        // One commit-combined event per combined call, naming its token.
        let combined = results.iter().filter(|(_, c)| c.combined).count();
        let events = rec.0.lock().unwrap().clone();
        let combined_events: Vec<_> = events
            .iter()
            .filter(|e| e.op == "commit-combined")
            .collect();
        assert_eq!(combined_events.len(), combined, "seed {seed}");
        for e in combined_events {
            assert!(e.token.is_some() && e.before == e.after, "{e:?}");
            assert!(ids.contains(&e.after.unwrap()));
        }
        assert!(ids.contains(&head));
        combined_seen += combined;
    }
    // The writes all share one token, so all but the first publisher combine.
    assert!(combined_seen > 0, "the test never combined a commit");
}
