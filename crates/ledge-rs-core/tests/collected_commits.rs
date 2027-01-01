//! Design 0016 (#262): a commit stays usable as long as its data exists.
//! Once GC deletes any of its data, the commit is retired, and no branch,
//! tag, reset, merge or revert may point at it again. No half-built branches.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_core::{
    CommitId, CopyOptions, Error, GcOptions, GcReport, MergeOptions, RepoOptions, Repository,
    TreeConfig,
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
        RepoOptions {
            // These tests are about what gc collects once nothing keeps a
            // deleted branch (design 0024 is tested in recovery.rs).
            recovery_window_days: Some(0),
            ..RepoOptions::default()
        },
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

/// An object store that pauses one write whose key contains `needle`, just
/// before or just after it reaches the store, until the test releases it.
#[derive(Debug)]
struct Gate {
    inner: Arc<dyn ObjectStore>,
    armed: Mutex<Option<Armed>>,
}

#[derive(Debug)]
struct Armed {
    needle: String,
    after: bool,
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemory::new()),
            armed: Mutex::new(None),
        })
    }

    /// Arm the gate; returns (reached, release).
    fn arm(&self, needle: &str, after: bool) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached_tx, reached_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.armed.lock().unwrap() = Some(Armed {
            needle: needle.to_owned(),
            after,
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }

    fn take(&self, location: &object_store::path::Path) -> Option<Armed> {
        let mut armed = self.armed.lock().unwrap();
        if armed
            .as_ref()
            .is_some_and(|a| location.as_ref().contains(&a.needle))
        {
            armed.take()
        } else {
            None
        }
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
        let Some(a) = self.take(location) else {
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
        self.inner.delete_stream(locations)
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
