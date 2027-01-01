//! Design 0016 (#262): a commit stays usable as long as its data exists.
//! Once GC deletes any of its data, the commit is retired, and no branch,
//! tag, reset, merge or revert may point at it again. No half-built branches.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_core::{
    CommitId, CopyOptions, Error, FsckOptions, GcOptions, GcReport, LocalStore, MergeOptions,
    RepoOptions, Repository, Store, TreeConfig,
};
use object_store::ObjectStore;
use object_store::memory::InMemory;
use tokio::sync::oneshot;

const NOW: GcOptions = GcOptions {
    grace: Duration::ZERO,
    dry_run: false,
};

async fn repo_on(store: Arc<dyn ObjectStore>) -> Repository {
    let r = Repository::create(
        store,
        "",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    // main holds one file, so other commits can share its data.
    r.create_branch("seed", "main").await.unwrap();
    let keep = r.upload(Bytes::from_static(b"kept")).await.unwrap();
    r.commit_changes(
        "seed",
        BTreeMap::from([("keep.csv".to_string(), Some(keep))]),
        "seed",
        BTreeMap::new(),
    )
    .await
    .unwrap();
    r.merge("seed", "main", &MergeOptions::default())
        .await
        .unwrap();
    r.delete_branch("seed").await.unwrap();
    r
}

async fn repo() -> Repository {
    repo_on(Arc::new(InMemory::new())).await
}

/// A commit on a branch that is then deleted; `unique` adds a file that only
/// this commit references, `shared` a metadata-only copy of main's file.
async fn orphan(r: &Repository, unique: bool, shared: bool) -> CommitId {
    r.create_branch("tmp", "main").await.unwrap();
    if shared {
        r.copy("tmp", "keep.csv", "copy.csv", &CopyOptions::default())
            .await
            .unwrap();
        r.commit("tmp", "copy", BTreeMap::new()).await.unwrap();
    }
    let id = if unique {
        let e = r.upload(Bytes::from_static(b"precious")).await.unwrap();
        r.commit_changes(
            "tmp",
            BTreeMap::from([("f".to_string(), Some(e))]),
            "add f",
            BTreeMap::new(),
        )
        .await
        .unwrap()
    } else {
        r.branch_state("tmp").await.unwrap().commit
    };
    r.delete_branch("tmp").await.unwrap();
    id
}

fn collected(e: Error, want: CommitId) {
    match e {
        Error::CommitCollected(id) => assert_eq!(id, want),
        other => panic!("expected CommitCollected({want}), got {other:?}"),
    }
}

#[tokio::test]
async fn a_collected_commit_is_refused_everywhere() {
    let r = repo().await;
    let id = orphan(&r, true, false).await;
    let main = r.branch_state("main").await.unwrap().commit;
    let rep = r.gc(NOW).await.unwrap();
    assert_eq!((rep.commits_retired, rep.data_deleted), (1, 1), "{rep:?}");

    let full = id.to_string();
    for reference in [full.as_str(), &full[..8]] {
        collected(r.create_branch("revived", reference).await.unwrap_err(), id);
        collected(r.create_tag("t", reference).await.unwrap_err(), id);
        collected(
            r.merge(reference, "main", &MergeOptions::default())
                .await
                .unwrap_err(),
            id,
        );
        collected(r.get(reference, "f").await.unwrap_err(), id);
    }
    r.create_branch("work", "main").await.unwrap();
    collected(r.reset_hard("work", &full).await.unwrap_err(), id);
    collected(r.revert("work", &full, None).await.unwrap_err(), id);

    // Nothing moved: no new refs, and main and work are where they were.
    assert!(!r.branches().await.unwrap().contains(&"revived".to_string()));
    assert_eq!(r.tags().await.unwrap(), vec![]);
    assert_eq!(r.branch_state("main").await.unwrap().commit, main);
    assert_eq!(r.branch_state("work").await.unwrap().commit, main);
    assert!(r.stat("main", "f").await.unwrap().is_none());
}

#[tokio::test]
async fn a_commit_stays_recoverable_while_its_data_exists() {
    let r = repo().await;
    // Only data shared with main: GC deletes nothing of it.
    let shared = orphan(&r, false, true).await;
    let rep = r.gc(NOW).await.unwrap();
    assert_eq!(rep.commits_retired, 0, "{rep:?}");
    r.create_branch("back", &shared.to_string()).await.unwrap();
    assert_eq!(
        r.get("back", "copy.csv").await.unwrap().unwrap(),
        Bytes::from_static(b"kept")
    );

    // Unique data younger than the grace period: nothing is deleted yet.
    let young = orphan(&r, true, false).await;
    let rep = r
        .gc(GcOptions {
            grace: Duration::from_hours(24),
            dry_run: false,
        })
        .await
        .unwrap();
    assert_eq!((rep.commits_retired, rep.data_deleted), (0, 0), "{rep:?}");
    r.create_branch("young", &young.to_string()).await.unwrap();
    assert_eq!(
        r.get("young", "f").await.unwrap().unwrap(),
        Bytes::from_static(b"precious")
    );
}

#[tokio::test]
async fn losing_any_data_retires_the_whole_commit() {
    let r = repo().await;
    // Shared data (survives) and unique data (deleted): the commit is gone.
    let id = orphan(&r, true, true).await;
    let rep = r.gc(NOW).await.unwrap();
    assert_eq!(rep.commits_retired, 1, "{rep:?}");
    collected(
        r.create_branch("half", &id.to_string()).await.unwrap_err(),
        id,
    );
    // Its parent only has shared data: still recoverable.
    let parent = r.commit_info(id).await.unwrap().parents[0];
    assert_eq!(
        r.gc(NOW).await.unwrap().commits_retired,
        0,
        "nothing new to retire"
    );
    r.create_branch("parent", &parent.to_string())
        .await
        .unwrap();
    assert!(r.get("parent", "copy.csv").await.unwrap().is_some());
}

#[tokio::test]
async fn a_dry_run_reports_but_retires_nothing() {
    let r = repo().await;
    let id = orphan(&r, true, false).await;
    let rep = r
        .gc(GcOptions {
            grace: Duration::ZERO,
            dry_run: true,
        })
        .await
        .unwrap();
    assert_eq!((rep.commits_retired, rep.data_deleted), (1, 1), "{rep:?}");
    r.create_branch("still", &id.to_string()).await.unwrap();
    assert!(r.get("still", "f").await.unwrap().is_some());
}

// ---- races, with controlled interleavings --------------------------------

/// An object store that pauses writes or deletes whose key contains `needle`,
/// just before or just after they reach the store, until the test releases them.
#[derive(Debug)]
struct Gate {
    inner: Arc<dyn ObjectStore>,
    armed: Arc<Mutex<Vec<Armed>>>,
}

#[derive(Debug)]
struct Armed {
    needle: String,
    after: bool,
    is_delete: bool,
    update_only: bool,
    payload_contains: Option<String>,
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

impl Gate {
    fn new() -> Arc<Self> {
        Self::on(Arc::new(InMemory::new()))
    }

    fn on(inner: Arc<dyn ObjectStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            armed: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Arm a put gate; returns (reached, release).
    fn arm(&self, needle: &str, after: bool) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        self.arm_put(needle, after, false, None)
    }

    /// Arm a put gate with optional `PutMode::Update` and body substring filters.
    fn arm_put(
        &self,
        needle: &str,
        after: bool,
        update_only: bool,
        payload_contains: Option<&str>,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached_tx, reached_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        self.armed.lock().unwrap().push(Armed {
            needle: needle.to_owned(),
            after,
            is_delete: false,
            update_only,
            payload_contains: payload_contains.map(str::to_owned),
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }

    /// Arm a delete gate; returns (reached, release).
    fn arm_delete(
        &self,
        needle: &str,
        after: bool,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached_tx, reached_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        self.armed.lock().unwrap().push(Armed {
            needle: needle.to_owned(),
            after,
            is_delete: true,
            update_only: false,
            payload_contains: None,
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }

    fn take_put(
        &self,
        location: &object_store::path::Path,
        payload: &object_store::PutPayload,
        opts: &object_store::PutOptions,
    ) -> Option<Armed> {
        let mut armed = self.armed.lock().unwrap();
        let is_update = matches!(opts.mode, object_store::PutMode::Update(_));
        let idx = armed.iter().position(|a| {
            !a.is_delete
                && location.as_ref().contains(&a.needle)
                && (!a.update_only || is_update)
                && a.payload_contains.as_ref().is_none_or(|sub| {
                    let body: Bytes = payload.iter().flatten().copied().collect();
                    let text = String::from_utf8_lossy(&body);
                    if sub.is_empty() {
                        body.is_empty()
                    } else {
                        text.contains(sub.as_str())
                    }
                })
        })?;
        Some(armed.remove(idx))
    }
}

impl std::fmt::Display for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Gate({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for Gate {
    async fn put_opts(
        &self,
        location: &object_store::path::Path,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        let Some(a) = self.take_put(location, &payload, &opts) else {
            return self.inner.put_opts(location, payload, opts).await;
        };
        if a.after {
            let res = self.inner.put_opts(location, payload, opts).await;
            let _ = a.reached.send(());
            let _ = a.release.await;
            res
        } else {
            let _ = a.reached.send(());
            let _ = a.release.await;
            self.inner.put_opts(location, payload, opts).await
        }
    }
    async fn put_multipart_opts(
        &self,
        location: &object_store::path::Path,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }
    async fn get_opts(
        &self,
        location: &object_store::path::Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        self.inner.get_opts(location, options).await
    }
    fn delete_stream(
        &self,
        locations: futures::stream::BoxStream<
            'static,
            object_store::Result<object_store::path::Path>,
        >,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::path::Path>> {
        use futures::StreamExt;
        let inner = self.inner.clone();
        let armed = self.armed.clone();
        let s = locations.then(move |res| {
            let inner = inner.clone();
            let armed = armed.clone();
            async move {
                let loc = res?;
                let matching = {
                    let mut guard = armed.lock().unwrap();
                    let idx = guard
                        .iter()
                        .position(|a| a.is_delete && loc.as_ref().contains(&a.needle));
                    idx.map(|i| guard.remove(i))
                };
                let Some(a) = matching else {
                    return inner
                        .delete_stream(futures::stream::once(async { Ok(loc) }).boxed())
                        .next()
                        .await
                        .unwrap();
                };
                if a.after {
                    let out = inner
                        .delete_stream(futures::stream::once(async { Ok(loc) }).boxed())
                        .next()
                        .await
                        .unwrap();
                    let _ = a.reached.send(());
                    let _ = a.release.await;
                    out
                } else {
                    let _ = a.reached.send(());
                    let _ = a.release.await;
                    inner
                        .delete_stream(futures::stream::once(async { Ok(loc) }).boxed())
                        .next()
                        .await
                        .unwrap()
                }
            }
        });
        Box::pin(s)
    }
    fn list(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &object_store::path::Path,
        to: &object_store::path::Path,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// The invariant: a branch that exists can read every file it lists.
async fn all_readable(r: &Repository, branch: &str) {
    for (path, _) in r.list(branch, "").await.unwrap() {
        r.get(branch, &path)
            .await
            .unwrap_or_else(|e| panic!("{branch}:{path} unreadable: {e}"));
    }
}

#[tokio::test]
async fn writer_checked_before_gc_ran_backs_out_after_writing() {
    // The writer passes its pre-check, GC then retires the commit and deletes
    // its data, then the writer writes its ref: its re-check must back out.
    let gate = Gate::new();
    let r = repo_on(gate.clone()).await;
    let id = orphan(&r, true, false).await;
    let (reached, release) = gate.arm("refs/branches/revived", false);
    let writer = {
        let r = r.clone();
        tokio::spawn(async move { r.create_branch("revived", &id.to_string()).await })
    };
    reached.await.unwrap();
    let rep: GcReport = r.gc(NOW).await.unwrap();
    assert_eq!((rep.commits_retired, rep.data_deleted), (1, 1), "{rep:?}");
    release.send(()).unwrap();
    collected(writer.await.unwrap().unwrap_err(), id);
    assert!(!r.branches().await.unwrap().contains(&"revived".to_string()));
}

#[tokio::test]
async fn gc_that_sees_the_new_ref_keeps_the_data() {
    // The writer's ref exists before GC reads the refs: the commit is
    // reachable, so GC neither retires it nor deletes its data.
    let gate = Gate::new();
    let r = repo_on(gate.clone()).await;
    let id = orphan(&r, true, false).await;
    let (reached, release) = gate.arm("refs/branches/revived", true);
    let writer = {
        let r = r.clone();
        tokio::spawn(async move { r.create_branch("revived", &id.to_string()).await })
    };
    reached.await.unwrap();
    let rep = r.gc(NOW).await.unwrap();
    assert_eq!((rep.commits_retired, rep.data_deleted), (0, 0), "{rep:?}");
    release.send(()).unwrap();
    assert_eq!(writer.await.unwrap().unwrap(), id);
    all_readable(&r, "revived").await;
}

#[tokio::test]
async fn writer_after_the_marker_is_refused_up_front() {
    // GC has written the marker but not yet deleted: a writer that starts now
    // is refused by its pre-check, and GC then deletes the data.
    let gate = Gate::new();
    let r = repo_on(gate.clone()).await;
    let id = orphan(&r, true, false).await;
    let (reached, release) = gate.arm("_ledge/gc/retired/", true);
    let gc = {
        let r = r.clone();
        tokio::spawn(async move { r.gc(NOW).await })
    };
    reached.await.unwrap();
    collected(
        r.create_branch("revived", &id.to_string())
            .await
            .unwrap_err(),
        id,
    );
    release.send(()).unwrap();
    let rep = gc.await.unwrap().unwrap();
    assert_eq!((rep.commits_retired, rep.data_deleted), (1, 1), "{rep:?}");
}

#[tokio::test]
async fn a_merge_that_raced_gc_moves_its_destination_back() {
    let gate = Gate::new();
    let r = repo_on(gate.clone()).await;
    let id = orphan(&r, true, false).await;
    let main = r.branch_state("main").await.unwrap().commit;
    // Pause the merge just before it moves main, run GC, then let it go.
    let (reached, release) = gate.arm("refs/branches/main", false);
    let merge = {
        let r = r.clone();
        tokio::spawn(async move {
            r.merge(&id.to_string(), "main", &MergeOptions::default())
                .await
        })
    };
    reached.await.unwrap();
    assert_eq!(r.gc(NOW).await.unwrap().data_deleted, 1);
    release.send(()).unwrap();
    collected(merge.await.unwrap().unwrap_err(), id);
    assert_eq!(r.branch_state("main").await.unwrap().commit, main);
    all_readable(&r, "main").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stress_gc_against_revival() {
    // Unordered races between GC and reviving a deleted branch, over many
    // seeds: whatever wins, a branch that exists can read all its files.
    for seed in 0..40u64 {
        let r = repo().await;
        let id = orphan(&r, true, true).await;
        let jitter = |n: u64| Duration::from_micros((seed.wrapping_mul(2_654_435_761) >> n) % 500);
        let (gc_delay, writer_delay) = (jitter(3), jitter(11));
        let gc = {
            let r = r.clone();
            tokio::spawn(async move {
                tokio::time::sleep(gc_delay).await;
                r.gc(NOW).await.unwrap()
            })
        };
        let writer = {
            let r = r.clone();
            tokio::spawn(async move {
                tokio::time::sleep(writer_delay).await;
                r.create_branch("revived", &id.to_string()).await
            })
        };
        let (_, w) = (gc.await.unwrap(), writer.await.unwrap());
        match w {
            Ok(_) => all_readable(&r, "revived").await,
            Err(e) => collected(e, id),
        }
        all_readable(&r, "main").await;
    }
}

fn retired_key_for(id: CommitId) -> String {
    let hex = id.to_string();
    format!("_ledge/gc/retired/{}/{hex}", &hex[..2])
}

async fn assert_fsck_clean(r: &Repository) {
    let rep = r.fsck(&FsckOptions::default()).await.unwrap();
    assert_eq!(rep.problems, vec![], "fsck problems: {rep:?}");
}

async fn marker_bytes(store: &Store, id: CommitId) -> Bytes {
    store
        .get(&retired_key_for(id))
        .await
        .unwrap()
        .expect("marker must never be deleted")
        .0
}

#[tokio::test]
async fn revived_branch_during_gc_is_released_and_mergeable() {
    // Exact #385 repro: GC snapshots refs before `revived` exists, then
    // pauses before writing its Claiming marker. `revived` is created and
    // finishes its own re-check while no marker exists. When GC resumes, it
    // claims, re-reads refs, sees `revived`, spares its data, and transitions
    // the marker to Released (never deleting it).
    let gate = Gate::new();
    let store = Store::new(gate.clone(), "");
    let r = repo_on(gate.clone()).await;
    let id = orphan(&r, true, true).await;

    let (reached, release) = gate.arm("_ledge/gc/retired/", false);
    let gc = {
        let r = r.clone();
        tokio::spawn(async move { r.gc(NOW).await })
    };
    reached.await.unwrap();

    assert_eq!(
        r.create_branch("revived", &id.to_string()).await.unwrap(),
        id
    );
    release.send(()).unwrap();
    let rep = gc.await.unwrap().unwrap();
    assert_eq!((rep.commits_retired, rep.data_deleted), (0, 0), "{rep:?}");

    let marker = marker_bytes(&store, id).await;
    assert_eq!(marker.as_ref(), br#"{"state":"released"}"#);

    all_readable(&r, "revived").await;
    r.create_branch("revived2", &id.to_string()).await.unwrap();
    r.create_tag("t", &id.to_string()).await.unwrap();
    r.merge("revived", "main", &MergeOptions::default())
        .await
        .unwrap();
    all_readable(&r, "main").await;
    assert_eq!(
        r.get("main", "f").await.unwrap().unwrap(),
        Bytes::from_static(b"precious")
    );
    assert_fsck_clean(&r).await;
}

#[tokio::test]
async fn released_commit_can_be_retired_if_deleted_again() {
    let gate = Gate::new();
    let store = Store::new(gate.clone(), "");
    let r = repo_on(gate.clone()).await;
    let id = orphan(&r, true, false).await;

    let (reached, release) = gate.arm("_ledge/gc/retired/", false);
    let gc = {
        let r = r.clone();
        tokio::spawn(async move { r.gc(NOW).await })
    };
    reached.await.unwrap();
    r.create_branch("revived", &id.to_string()).await.unwrap();
    release.send(()).unwrap();
    let rep1 = gc.await.unwrap().unwrap();
    assert_eq!(
        (rep1.commits_retired, rep1.data_deleted),
        (0, 0),
        "{rep1:?}"
    );
    assert_eq!(
        marker_bytes(&store, id).await.as_ref(),
        br#"{"state":"released"}"#
    );

    // Delete again and re-run GC: Released -> Claiming -> Retired (0 bytes).
    r.delete_branch("revived").await.unwrap();
    let rep2 = r.gc(NOW).await.unwrap();
    assert_eq!(
        (rep2.commits_retired, rep2.data_deleted),
        (1, 1),
        "{rep2:?}"
    );
    assert_eq!(marker_bytes(&store, id).await.as_ref(), b"");
    collected(
        r.create_branch("again", &id.to_string()).await.unwrap_err(),
        id,
    );
    assert_fsck_clean(&r).await;
}

#[tokio::test]
async fn overlapping_gc_escalates_claim_and_never_violates_f1() {
    // Subcases 1 & 2: GC A writes Claiming(A) and pauses; writer W passed its
    // pre-check before A wrote Claiming(A) and pauses before writing its ref;
    // GC B sees Claiming(A), escalates to permanent Retired (0 bytes), and
    // pauses before deleting data. Test BOTH orderings of W's ref write vs.
    // B's delete.
    for writer_first in [true, false] {
        let gate = Gate::new();
        let store = Store::new(gate.clone(), "");
        let r = repo_on(gate.clone()).await;
        let id = orphan(&r, true, false).await;

        let (w_reached, w_release) = gate.arm("refs/branches/revived", false);
        let writer = {
            let r = r.clone();
            tokio::spawn(async move { r.create_branch("revived", &id.to_string()).await })
        };
        w_reached.await.unwrap();

        let (a_reached, a_release) = gate.arm_put("_ledge/gc/retired/", true, false, None);
        let gc_a = {
            let r = r.clone();
            tokio::spawn(async move { r.gc(NOW).await })
        };
        a_reached.await.unwrap();

        let (b_del_reached, b_del_release) = gate.arm_delete("data/", false);
        let gc_b = {
            let r = r.clone();
            tokio::spawn(async move { r.gc(NOW).await })
        };
        b_del_reached.await.unwrap();
        // B already escalated Claiming(A) -> permanent Retired (0 bytes).
        assert_eq!(marker_bytes(&store, id).await.as_ref(), b"");

        if writer_first {
            w_release.send(()).unwrap();
            collected(writer.await.unwrap().unwrap_err(), id);
            b_del_release.send(()).unwrap();
        } else {
            b_del_release.send(()).unwrap();
            let rep_b = gc_b.await.unwrap().unwrap();
            assert_eq!(rep_b.data_deleted, 1, "{rep_b:?}");
            w_release.send(()).unwrap();
            collected(writer.await.unwrap().unwrap_err(), id);
            a_release.send(()).unwrap();
            gc_a.await.unwrap().unwrap();
            assert!(!r.branches().await.unwrap().contains(&"revived".to_string()));
            assert_fsck_clean(&r).await;
            continue;
        }
        let rep_b = gc_b.await.unwrap().unwrap();
        assert_eq!(rep_b.data_deleted, 1, "{rep_b:?}");
        a_release.send(()).unwrap();
        gc_a.await.unwrap().unwrap();
        assert!(!r.branches().await.unwrap().contains(&"revived".to_string()));
        assert_fsck_clean(&r).await;
    }

    // Subcase 3 (release wins over stale escalation): both A and B snapshot
    // before `revived` exists. A writes Claiming(A) and pauses before its
    // Released CAS; B reads Claiming(A) and pauses before its escalation CAS
    // (expecting A's Claiming version). A releases to Released; B's stale
    // escalation fails, B retries Claiming(B), re-reads refs, sees `revived`,
    // spares its data, and leaves Released.
    let gate = Gate::new();
    let store = Store::new(gate.clone(), "");
    let r = repo_on(gate.clone()).await;
    let id = orphan(&r, true, true).await;

    let (a_pre, a_pre_rel) = gate.arm_put("_ledge/gc/retired/", false, false, None);
    let gc_a = {
        let r = r.clone();
        tokio::spawn(async move { r.gc(NOW).await })
    };
    a_pre.await.unwrap();

    let (b_pre, b_pre_rel) = gate.arm_put("_ledge/gc/retired/", false, false, None);
    let gc_b = {
        let r = r.clone();
        tokio::spawn(async move { r.gc(NOW).await })
    };
    b_pre.await.unwrap();

    r.create_branch("revived", &id.to_string()).await.unwrap();

    let (a_rel_gate, a_rel_go) =
        gate.arm_put("_ledge/gc/retired/", false, true, Some(r#""released""#));
    a_pre_rel.send(()).unwrap();
    a_rel_gate.await.unwrap();

    let (b_esc_gate, b_esc_go) = gate.arm_put("_ledge/gc/retired/", false, true, Some(""));
    b_pre_rel.send(()).unwrap();
    b_esc_gate.await.unwrap();

    a_rel_go.send(()).unwrap();
    let rep_a = gc_a.await.unwrap().unwrap();
    assert_eq!(
        (rep_a.commits_retired, rep_a.data_deleted),
        (0, 0),
        "{rep_a:?}"
    );

    b_esc_go.send(()).unwrap();
    let rep_b = gc_b.await.unwrap().unwrap();
    assert_eq!(
        (rep_b.commits_retired, rep_b.data_deleted),
        (0, 0),
        "{rep_b:?}"
    );

    assert_eq!(
        marker_bytes(&store, id).await.as_ref(),
        br#"{"state":"released"}"#
    );
    all_readable(&r, "revived").await;
    r.merge("revived", "main", &MergeOptions::default())
        .await
        .unwrap();
    all_readable(&r, "main").await;
    assert_fsck_clean(&r).await;
}

#[tokio::test]
async fn local_store_claim_release_and_retire() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::on(LocalStore::arc(dir.path()).unwrap());
    let store = Store::new(gate.clone(), "");
    let r = repo_on(gate.clone()).await;
    let id = orphan(&r, true, false).await;

    // Claim (PutMode::Create -> Version) -> revive -> Release (PutMode::Update).
    let (reached, release) = gate.arm("_ledge/gc/retired/", false);
    let gc = {
        let r = r.clone();
        tokio::spawn(async move { r.gc(NOW).await })
    };
    reached.await.unwrap();
    r.create_branch("revived", &id.to_string()).await.unwrap();
    release.send(()).unwrap();
    let rep1 = gc.await.unwrap().unwrap();
    assert_eq!(
        (rep1.commits_retired, rep1.data_deleted),
        (0, 0),
        "{rep1:?}"
    );
    assert_eq!(
        marker_bytes(&store, id).await.as_ref(),
        br#"{"state":"released"}"#
    );
    r.create_branch("dest", "main").await.unwrap();
    r.merge("revived", "dest", &MergeOptions::default())
        .await
        .unwrap();
    all_readable(&r, "dest").await;

    // Delete both refs and re-run GC: Released -> Claiming -> Retired (0 bytes).
    r.delete_branch("dest").await.unwrap();
    r.delete_branch("revived").await.unwrap();
    // Both `id` and the merge commit on `dest` reference the doomed file.
    let rep2 = r.gc(NOW).await.unwrap();
    assert_eq!(
        (rep2.commits_retired, rep2.data_deleted),
        (2, 1),
        "{rep2:?}"
    );
    assert_eq!(marker_bytes(&store, id).await.as_ref(), b"");
    collected(
        r.create_branch("again", &id.to_string()).await.unwrap_err(),
        id,
    );
    all_readable(&r, "main").await;
    assert_fsck_clean(&r).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stress_overlapping_gc_against_revival() {
    for seed in 0..30u64 {
        let r = repo().await;
        let id = orphan(&r, true, true).await;
        let jitter = |n: u64| Duration::from_micros((seed.wrapping_mul(2_654_435_761) >> n) % 500);
        let (gc1_delay, gc2_delay, writer_delay) = (jitter(3), jitter(7), jitter(11));
        let gc1 = {
            let r = r.clone();
            tokio::spawn(async move {
                tokio::time::sleep(gc1_delay).await;
                r.gc(NOW).await
            })
        };
        let gc2 = {
            let r = r.clone();
            tokio::spawn(async move {
                tokio::time::sleep(gc2_delay).await;
                r.gc(NOW).await
            })
        };
        let writer = {
            let r = r.clone();
            tokio::spawn(async move {
                tokio::time::sleep(writer_delay).await;
                r.create_branch("revived", &id.to_string()).await
            })
        };
        let (_, _, w) = (
            gc1.await.unwrap().unwrap(),
            gc2.await.unwrap().unwrap(),
            writer.await.unwrap(),
        );
        match w {
            Ok(_) => all_readable(&r, "revived").await,
            Err(e) => collected(e, id),
        }
        all_readable(&r, "main").await;
        assert_fsck_clean(&r).await;
    }
}

#[tokio::test]
async fn dry_run_on_released_marker_reports_without_mutating() {
    let gate = Gate::new();
    let store = Store::new(gate.clone(), "");
    let r = repo_on(gate.clone()).await;
    let id = orphan(&r, true, false).await;

    let (reached, release) = gate.arm("_ledge/gc/retired/", false);
    let gc = {
        let r = r.clone();
        tokio::spawn(async move { r.gc(NOW).await })
    };
    reached.await.unwrap();
    r.create_branch("revived", &id.to_string()).await.unwrap();
    release.send(()).unwrap();
    assert_eq!(gc.await.unwrap().unwrap().data_deleted, 0);
    assert_eq!(
        marker_bytes(&store, id).await.as_ref(),
        br#"{"state":"released"}"#
    );

    r.delete_branch("revived").await.unwrap();
    let dry = r
        .gc(GcOptions {
            grace: Duration::ZERO,
            dry_run: true,
        })
        .await
        .unwrap();
    assert_eq!((dry.commits_retired, dry.data_deleted), (1, 1), "{dry:?}");
    assert_eq!(
        marker_bytes(&store, id).await.as_ref(),
        br#"{"state":"released"}"#
    );
    r.create_branch("still_usable", &id.to_string())
        .await
        .unwrap();
    all_readable(&r, "still_usable").await;
    assert_fsck_clean(&r).await;
}

#[tokio::test]
async fn reviving_one_of_two_commits_sharing_doomed_data_releases_both() {
    let gate = Gate::new();
    let store = Store::new(gate.clone(), "");
    let r = repo_on(gate.clone()).await;

    // `u` introduces unique file `f`; `v` inherits `f` and adds only a
    // metadata-only copy of `main`'s `keep.csv`. Both `u` and `v` are doomed
    // only because of `f`.
    r.create_branch("tmp", "main").await.unwrap();
    let e = r
        .upload(Bytes::from_static(b"shared-doomed"))
        .await
        .unwrap();
    let u = r
        .commit_changes(
            "tmp",
            BTreeMap::from([("f".to_string(), Some(e))]),
            "add f",
            BTreeMap::new(),
        )
        .await
        .unwrap();
    r.copy("tmp", "keep.csv", "copy.csv", &CopyOptions::default())
        .await
        .unwrap();
    let v = r.commit("tmp", "copy keep", BTreeMap::new()).await.unwrap();
    r.delete_branch("tmp").await.unwrap();

    // Pause both `u` and `v` before writing their Claiming markers.
    let (r1, go1) = gate.arm("_ledge/gc/retired/", false);
    let (r2, go2) = gate.arm("_ledge/gc/retired/", false);
    let gc = {
        let r = r.clone();
        tokio::spawn(async move { r.gc(NOW).await })
    };
    r1.await.unwrap();
    r2.await.unwrap();

    // Revive only `u`: this saves `f`, so `v` loses zero data as well.
    r.create_branch("revived_u", &u.to_string()).await.unwrap();
    go1.send(()).unwrap();
    go2.send(()).unwrap();

    let rep = gc.await.unwrap().unwrap();
    assert_eq!((rep.commits_retired, rep.data_deleted), (0, 0), "{rep:?}");
    assert_eq!(
        marker_bytes(&store, u).await.as_ref(),
        br#"{"state":"released"}"#
    );
    assert_eq!(
        marker_bytes(&store, v).await.as_ref(),
        br#"{"state":"released"}"#
    );
    r.create_branch("from_v", &v.to_string()).await.unwrap();
    all_readable(&r, "from_v").await;
    r.merge("from_v", "main", &MergeOptions::default())
        .await
        .unwrap();
    all_readable(&r, "main").await;
    assert_fsck_clean(&r).await;
}
