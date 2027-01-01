//! Design 0024 (#279): a deleted branch, a deleted tag and the head that
//! `reset --hard` leaves stay recoverable for the recovery window, whatever
//! the age of their data, because their tombstones are roots for GC.

mod slow_store;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_core::{
    CommitId, Error, FsckOptions, GcOptions, ProblemKind, RepoOptions, Repository, Store,
    TombstoneKind, TreeConfig,
};
use object_store::memory::InMemory;
use slow_store::{Event, Latency, Op, SlowStore};

const RETAINED: &str = "_ledge/gc/retained";
const TMP_REF: &str = "refs/branches/tmp";

/// Every object is older than a grace period of zero.
const DELETE_NOW: GcOptions = GcOptions {
    grace: Duration::ZERO,
    dry_run: false,
};

struct Fixture {
    slow: Arc<SlowStore>,
    /// The same objects, without pauses or records.
    raw: Store,
    r: Repository,
}

async fn fixture() -> Fixture {
    let mem = Arc::new(InMemory::new());
    let slow = SlowStore::over(mem.clone(), Latency::NONE);
    let r = Repository::create(
        slow.clone(),
        "",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    let raw = Store::new(mem, "");
    Fixture { slow, raw, r }
}

/// A branch `tmp` with two commits, each with a file only it has.
async fn tmp(r: &Repository) -> CommitId {
    r.create_branch("tmp", "main").await.unwrap();
    for f in ["old", "new"] {
        r.put("tmp", f, Bytes::from(f)).await.unwrap();
        r.commit("tmp", f, BTreeMap::new()).await.unwrap();
    }
    r.resolve("tmp").await.unwrap()
}

/// `commit` can be brought back, and all its files read.
async fn assert_recoverable(r: &Repository, commit: CommitId) {
    r.create_branch("back", &commit.to_string()).await.unwrap();
    let files = r.list("back", "").await.unwrap();
    assert_eq!(files.len(), 2);
    for (path, _) in files {
        assert_eq!(r.get("back", &path).await.unwrap().unwrap(), path);
    }
}

async fn assert_collected(r: &Repository, commit: CommitId) {
    let e = r.create_branch("back", &commit.to_string()).await;
    assert!(
        matches!(e, Err(Error::CommitCollected(id)) if id == commit),
        "{e:?}"
    );
}

impl Fixture {
    /// Let the window of every tombstone end.
    async fn expire(&self) {
        for key in self.raw.list(RETAINED).await.unwrap() {
            let (bytes, _) = self.raw.get(&key).await.unwrap().unwrap();
            let mut t: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            t["expires_ms"] = 1.into();
            self.raw.put(&key, t.to_string().into()).await.unwrap();
        }
    }

    async fn gc_deletes(&self, data: usize) {
        let rep = self.r.gc(DELETE_NOW).await.unwrap();
        assert_eq!(rep.data_deleted, data, "{rep:?}");
    }
}

// ---- the guarantee ---------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum How {
    Branch,
    Tag,
    ResetHard,
}

/// Leave `tmp`'s two commits behind.
async fn leave(r: &Repository, how: How) -> CommitId {
    let commit = tmp(r).await;
    match how {
        How::Branch => r.delete_branch("tmp").await.unwrap(),
        How::Tag => {
            r.create_tag("v1", "tmp").await.unwrap();
            r.set_recovery_window(0).await.unwrap(); // only the tag's counts
            r.delete_branch("tmp").await.unwrap();
            r.set_recovery_window(7).await.unwrap();
            r.delete_tag("v1").await.unwrap();
        }
        How::ResetHard => {
            r.reset_hard("tmp", "main").await.unwrap();
        }
    }
    commit
}

#[tokio::test]
async fn what_is_left_behind_survives_gc_until_its_window_ends() {
    for (how, kind, name) in [
        (How::Branch, TombstoneKind::Delete, "tmp"),
        (How::Tag, TombstoneKind::DeleteTag, "v1"),
        (How::ResetHard, TombstoneKind::ResetHard, "tmp"),
    ] {
        // Within the window.
        let f = fixture().await;
        let commit = leave(&f.r, how).await;
        f.gc_deletes(0).await;
        let left = f.r.deleted_branches().await.unwrap();
        assert_eq!(left.len(), 1, "{how:?}: {left:?}");
        let t = &left[0];
        assert_eq!((t.kind, t.name.as_str(), t.commit), (kind, name, commit));
        assert_eq!(t.expires_ms - t.time_ms, 7 * 24 * 60 * 60 * 1000);
        assert_eq!((t.committer.as_str(), &t.author), ("ledge", &None));
        assert_recoverable(&f.r, commit).await;

        // After it.
        let f = fixture().await;
        let commit = leave(&f.r, how).await;
        f.expire().await;
        let dry = GcOptions {
            dry_run: true,
            ..DELETE_NOW
        };
        assert_eq!(f.r.gc(dry).await.unwrap().data_deleted, 2);
        assert_eq!(f.raw.list(RETAINED).await.unwrap().len(), 1, "dry run");
        f.gc_deletes(2).await;
        assert_eq!(f.r.deleted_branches().await.unwrap(), vec![]);
        assert_collected(&f.r, commit).await;
    }
}

#[tokio::test]
async fn after_the_window_a_commit_lives_until_its_data_is_deleted() {
    // Design 0016's rule takes over: an expired tombstone alone ends nothing.
    let f = fixture().await;
    let commit = leave(&f.r, How::Branch).await;
    f.expire().await;
    let young = GcOptions {
        grace: Duration::from_hours(24),
        dry_run: false,
    };
    assert_eq!(f.r.gc(young).await.unwrap().data_deleted, 0);
    assert_eq!(f.r.deleted_branches().await.unwrap(), vec![]);
    assert_recoverable(&f.r, commit).await;
}

#[tokio::test]
async fn deleting_a_name_twice_keeps_both_commits_newest_first() {
    let f = fixture().await;
    let first = leave(&f.r, How::Branch).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    f.r.create_branch("tmp", "main").await.unwrap();
    f.r.put("tmp", "x", Bytes::from("x")).await.unwrap();
    let second = f.r.commit("tmp", "x", BTreeMap::new()).await.unwrap();
    f.r.delete_branch("tmp").await.unwrap();
    let left = f.r.deleted_branches().await.unwrap();
    let commits: Vec<CommitId> = left.iter().map(|t| t.commit).collect();
    assert_eq!(commits, [second, first]);
    f.gc_deletes(0).await;
}

#[tokio::test]
async fn a_reset_to_the_same_commit_leaves_nothing_behind() {
    let f = fixture().await;
    tmp(&f.r).await;
    f.r.reset_hard("tmp", "tmp").await.unwrap();
    assert_eq!(f.r.deleted_branches().await.unwrap(), vec![]);
}

// ---- the setting and purge --------------------------------------------------

#[tokio::test]
async fn a_window_of_zero_keeps_nothing_and_a_change_only_affects_later_deletes() {
    let f = fixture().await;
    let kept = leave(&f.r, How::Branch).await;
    f.r.set_recovery_window(0).await.unwrap();
    assert_eq!(f.r.recovery_window().await.unwrap(), 0);
    f.r.create_branch("tmp", "main").await.unwrap();
    f.r.put("tmp", "x", Bytes::from("x")).await.unwrap();
    f.r.commit("tmp", "x", BTreeMap::new()).await.unwrap();
    f.r.delete_branch("tmp").await.unwrap();
    assert_eq!(f.raw.list(RETAINED).await.unwrap().len(), 1);
    f.gc_deletes(1).await; // only x: the first keeps the promise made for it
    assert_recoverable(&f.r, kept).await;

    let e = f.r.set_recovery_window(3651).await.unwrap_err();
    assert!(matches!(e, Error::Invalid { .. }), "{e:?}");
}

#[tokio::test]
async fn a_repository_without_the_setting_has_seven_days() {
    let f = fixture().await;
    let (bytes, _) = f.raw.get("_ledge/repo.json").await.unwrap().unwrap();
    let cfg: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(cfg.get("recovery_window_days").is_none(), "{cfg}");
    assert_eq!(f.r.recovery_window().await.unwrap(), 7);

    // Changing one setting keeps the other.
    f.r.set_recovery_window(30).await.unwrap();
    f.r.set_protected_branches(vec!["rel-*".into()])
        .await
        .unwrap();
    f.r.forget_cached_settings();
    assert_eq!(f.r.recovery_window().await.unwrap(), 30);
    assert_eq!(f.r.protected_branches().await.unwrap(), ["rel-*"]);
}

#[tokio::test]
async fn purge_ends_the_window_early() {
    let f = fixture().await;
    let commit = leave(&f.r, How::Branch).await;
    let id = f.r.deleted_branches().await.unwrap()[0].id.clone();
    f.r.purge_deleted(&id).await.unwrap();
    assert_eq!(f.r.deleted_branches().await.unwrap(), vec![]);
    f.gc_deletes(2).await;
    assert_collected(&f.r, commit).await;

    let e = f.r.purge_deleted(&id).await.unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    for bad in ["", "../retired/x", "a/b", "a.json"] {
        let e = f.r.purge_deleted(bad).await.unwrap_err();
        assert!(matches!(e, Error::Invalid { .. }), "{bad}: {e:?}");
    }
}

// ---- damage and mixed versions -----------------------------------------------

#[tokio::test]
async fn damaged_tombstones_are_reported_and_never_stop_gc() {
    let f = fixture().await;
    let commit = leave(&f.r, How::Branch).await;
    let key = f.raw.list(RETAINED).await.unwrap().remove(0);
    let (good, _) = f.raw.get(&key).await.unwrap().unwrap();
    let mut t: serde_json::Value = serde_json::from_slice(&good).unwrap();
    t["commit"] = "ab".repeat(32).into();
    for (id, body) in [
        ("junk", "not json".to_owned()),
        ("missing", t.to_string()),
        ("v2", r#"{"v":2}"#.to_owned()),
    ] {
        let key = format!("{RETAINED}/{id}.json");
        f.raw.put(&key, body.into()).await.unwrap();
    }
    let rep = f.r.fsck(&FsckOptions::default()).await.unwrap();
    let mut found: Vec<&str> = rep
        .problems
        .iter()
        .inspect(|p| assert_eq!(p.kind, ProblemKind::TombstoneCorrupt, "{p:?}"))
        .map(|p| p.key.rsplit('/').next().unwrap())
        .collect();
    found.sort_unstable();
    assert_eq!(found, ["junk.json", "missing.json", "v2.json"]);

    f.gc_deletes(0).await;
    assert_recoverable(&f.r, commit).await;
    f.r.purge_deleted("junk").await.unwrap(); // a way to get rid of one
}

#[tokio::test]
async fn a_tombstone_of_a_commit_an_older_gc_retired_is_dropped() {
    let f = fixture().await;
    let commit = leave(&f.r, How::Branch).await;
    let hex = commit.to_string();
    let marker = format!("_ledge/gc/retired/{}/{hex}", &hex[..2]);
    f.raw.put(&marker, Bytes::new()).await.unwrap();
    f.r.gc(DELETE_NOW).await.unwrap();
    assert_eq!(f.r.deleted_branches().await.unwrap(), vec![]);
    assert_collected(&f.r, commit).await;
}

// ---- races --------------------------------------------------------------------

/// A delete's two writes (W1 the tombstone, W2 the ref) and GC's two reads
/// (G1 the refs, G2 the tombstones), in every order that keeps W1 < W2 and
/// G1 < G2.
#[tokio::test]
async fn a_delete_racing_gc_is_never_missed() {
    /// Where the delete is held while GC goes on, and the other way round.
    #[derive(Clone, Copy, Debug)]
    enum Order {
        GcBeforeW1,
        GcBetweenWrites,
        DeleteBeforeG1,
        DeleteBetweenReads,
        W1BetweenReads,
        W2BetweenReads,
    }
    for order in [
        Order::GcBeforeW1,
        Order::GcBetweenWrites,
        Order::DeleteBeforeG1,
        Order::DeleteBetweenReads,
        Order::W1BetweenReads,
        Order::W2BetweenReads,
    ] {
        let f = fixture().await;
        let commit = tmp(&f.r).await;
        let delete = || {
            let r = f.r.clone();
            tokio::spawn(async move { r.delete_branch("tmp").await.unwrap() })
        };
        let gc = || {
            let r = f.r.clone();
            tokio::spawn(async move { r.gc(DELETE_NOW).await.unwrap() })
        };
        // The delete reads the ref again between its two writes.
        let hold_tombstone_put = || f.slow.pause(Op::Put, RETAINED, 0);
        let hold_ref_delete = || f.slow.pause(Op::Get, TMP_REF, 1);
        let hold_ref_read = || f.slow.pause(Op::Get, TMP_REF, 0);
        let hold_tombstone_list = || f.slow.pause(Op::List, RETAINED, 0);
        let rep = match order {
            Order::GcBeforeW1 | Order::GcBetweenWrites => {
                let p = match order {
                    Order::GcBeforeW1 => hold_tombstone_put(),
                    _ => hold_ref_delete(),
                };
                let d = delete();
                p.reached.notified().await;
                let rep = gc().await.unwrap();
                p.release.notify_one();
                d.await.unwrap();
                rep
            }
            Order::DeleteBeforeG1 | Order::DeleteBetweenReads => {
                let p = match order {
                    Order::DeleteBeforeG1 => hold_ref_read(),
                    _ => hold_tombstone_list(),
                };
                let g = gc();
                p.reached.notified().await;
                delete().await.unwrap();
                p.release.notify_one();
                g.await.unwrap()
            }
            Order::W1BetweenReads => {
                // G1, W1, G2, W2
                let g2 = hold_tombstone_list();
                let g = gc();
                g2.reached.notified().await;
                let w2 = hold_ref_delete();
                let d = delete();
                w2.reached.notified().await;
                g2.release.notify_one();
                let rep = g.await.unwrap();
                w2.release.notify_one();
                d.await.unwrap();
                rep
            }
            Order::W2BetweenReads => {
                // W1, G1, W2, G2
                let w2 = hold_ref_delete();
                let d = delete();
                w2.reached.notified().await;
                let g2 = hold_tombstone_list();
                let g = gc();
                g2.reached.notified().await;
                w2.release.notify_one();
                d.await.unwrap();
                g2.release.notify_one();
                g.await.unwrap()
            }
        };
        assert_eq!(rep.data_deleted, 0, "{order:?}: {rep:?}");
        assert!(!f.r.branches().await.unwrap().contains(&"tmp".into()));
        f.gc_deletes(0).await;
        assert_recoverable(&f.r, commit).await;
    }
}

#[tokio::test]
async fn a_branch_that_moves_while_it_is_deleted_leaves_both_heads() {
    let f = fixture().await;
    let before = tmp(&f.r).await;
    // Held after its first tombstone, before it reads the branch again.
    let p = f.slow.pause(Op::Get, TMP_REF, 1);
    let d = {
        let r = f.r.clone();
        tokio::spawn(async move { r.delete_branch("tmp").await })
    };
    p.reached.notified().await;
    let raw = Repository::open(f.slow.clone(), "", RepoOptions::default())
        .await
        .unwrap();
    raw.put("tmp", "late", Bytes::from("late")).await.unwrap();
    let late = raw.commit("tmp", "late", BTreeMap::new()).await.unwrap();
    p.release.notify_one();
    d.await.unwrap().unwrap();
    let mut left: Vec<CommitId> =
        f.r.deleted_branches()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.commit)
            .collect();
    left.sort();
    let mut want = vec![before, late];
    want.sort();
    assert_eq!(left, want);
    f.gc_deletes(0).await;
}

// ---- the two ordering rules (design 0024) -------------------------------------

fn is_ref(e: &Event) -> bool {
    e.path.starts_with("_ledge/refs")
}

/// W1 → W2: the tombstone is stored before the ref is written or deleted.
#[tokio::test]
async fn the_tombstone_is_stored_before_the_ref_is_touched() {
    let f = fixture().await;
    f.slow.set_latency(false);
    tmp(&f.r).await;
    f.r.create_tag("v1", "tmp").await.unwrap();
    f.slow.take_events();
    for step in 0..3 {
        match step {
            0 => drop(f.r.reset_hard("tmp", "tmp~1").await.unwrap()),
            1 => f.r.delete_branch("tmp").await.unwrap(),
            _ => f.r.delete_tag("v1").await.unwrap(),
        }
        let events = f.slow.take_events();
        let stored = events
            .iter()
            .position(|e| e.op == Op::Put && e.done && e.path.starts_with(RETAINED))
            .unwrap_or_else(|| panic!("step {step}: no tombstone in {events:?}"));
        let touched = events
            .iter()
            .position(|e| is_ref(e) && matches!(e.op, Op::Put | Op::Delete))
            .unwrap_or_else(|| panic!("step {step}: no ref write in {events:?}"));
        assert!(stored < touched, "step {step}: {events:?}");
    }
}

/// If the tombstone can't be stored, nothing is deleted.
#[tokio::test]
async fn a_tombstone_that_fails_stops_the_delete() {
    let f = fixture().await;
    let commit = tmp(&f.r).await;
    f.slow.ambiguous_put(RETAINED);
    f.r.delete_branch("tmp").await.unwrap_err();
    assert_eq!(f.r.resolve("tmp").await.unwrap(), commit);
    f.slow.ambiguous_put(RETAINED);
    f.r.reset_hard("tmp", "main").await.unwrap_err();
    assert_eq!(f.r.resolve("tmp").await.unwrap(), commit);
}

/// G1 → G2: in every snapshot GC takes, the tombstones are listed only once
/// every ref has been read. Joining the two reads would fail this.
#[tokio::test]
async fn gc_lists_the_tombstones_only_after_every_ref_is_read() {
    let f = fixture().await;
    leave(&f.r, How::Branch).await;
    f.r.create_branch("dev", "main").await.unwrap();
    f.r.create_tag("v1", "main").await.unwrap();
    f.r.put("dev", "x", Bytes::from("x")).await.unwrap();
    f.r.reset("dev", ledge_rs_core::ResetScope::All)
        .await
        .unwrap(); // something to delete, so GC re-reads the refs
    f.slow.take_events();
    f.gc_deletes(1).await;

    let (mut snapshots, mut in_flight) = (0, 0);
    // Refs read since the last listing of the tombstones.
    let (mut lists, mut gets) = (0, 0);
    let events = f.slow.take_events();
    for (i, e) in events.iter().enumerate() {
        match (e.op, is_ref(e)) {
            (Op::List, true) => lists += 1,
            (Op::Get, true) if e.done => {
                in_flight -= 1;
                gets += 1;
            }
            (Op::Get, true) => in_flight += 1,
            (Op::List, false) if e.path.starts_with(RETAINED) => {
                // The last listing, for the expired ones, follows no snapshot.
                if !events[i..].iter().any(is_ref) && lists == 0 {
                    continue;
                }
                assert_eq!(in_flight, 0, "event {i}: {events:?}");
                assert_eq!((lists, gets), (2, 3), "event {i}: {events:?}");
                snapshots += 1;
                (lists, gets) = (0, 0);
            }
            _ => {}
        }
    }
    assert_eq!(snapshots, 3, "{events:?}");
    assert_eq!((lists, gets), (0, 0), "a snapshot without tombstones");
}
