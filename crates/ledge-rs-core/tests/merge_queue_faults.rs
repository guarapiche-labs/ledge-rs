//! The merge queue's publish step under faults (design 0019, "Failures";
//! design 0016): a compare-and-swap that failed without being applied, one
//! that lost to another process, a store that keeps failing, a destination
//! that became dirty while merges waited, a batch backed out because GC
//! collected one of its sources, and a batch member whose source an earlier
//! member already brought in part of (#348).
//!
//! Each test holds one publish at its compare-and-swap ([`Faults::pause_put`])
//! so the merges queued behind it form the next batch in a known order.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::stream::BoxStream;
use ledge_rs_core::{
    CommitId, Error, GcOptions, MergeOptions, QueueObserver, RepoOptions, Repository, TreeConfig,
};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use tokio::sync::oneshot;

/// Where every branch head lives.
const MAIN_REF: &str = "_ledge/refs/branches/main";

/// A pause armed on the next put whose path contains `needle`.
#[derive(Debug)]
struct Pause {
    needle: String,
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// How a put goes wrong (see [`Faults::break_puts`]).
#[derive(Clone, Copy, Debug)]
enum Broken {
    /// Applied, but the caller sees an error (a lost response).
    Applied,
    /// Refused as if another writer had moved the key (a lost CAS).
    Lost,
    /// The task making the request panics.
    Panic,
}

/// A put that timed out to the caller while still in flight and can be applied
/// to the store later ([`Faults::stall_put`], [`Faults::apply`]).
#[derive(Debug)]
struct StalledPut {
    location: Path,
    payload: PutPayload,
    opts: PutOptions,
}

/// Armed to capture one put, wait for `resume`, and return a timeout error
/// without applying it yet.
#[derive(Debug)]
struct Stall {
    needle: String,
    skip: usize,
    captured: oneshot::Sender<StalledPut>,
    resume: oneshot::Receiver<()>,
}

/// `InMemory` that can hold one put before it is applied, hold one read,
/// fail puts to a path without applying them (a request that never
/// arrived), break puts in other ways, stall a put to land later, and fail
/// reads.
#[derive(Debug, Default)]
struct Faults {
    inner: InMemory,
    put: Mutex<Option<Pause>>,
    get: Mutex<Option<Pause>>,
    fail: Mutex<Option<(String, usize, usize)>>,
    broken: Mutex<Option<(String, Broken, usize)>>,
    fail_get: Mutex<Option<(String, usize)>>,
    stall: Mutex<Option<Stall>>,
}

/// Arm `slot` for `needle`: (reached, release).
fn arm(slot: &Mutex<Option<Pause>>, needle: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (reached, reached_rx) = oneshot::channel();
    let (release_tx, release) = oneshot::channel();
    *slot.lock().unwrap() = Some(Pause {
        needle: needle.to_owned(),
        reached,
        release,
    });
    (reached_rx, release_tx)
}

/// Hold the request to `location` if `slot` is armed for it.
async fn hold(slot: &Mutex<Option<Pause>>, location: &Path) {
    let taken = {
        let mut armed = slot.lock().unwrap();
        if armed
            .as_ref()
            .is_some_and(|p| location.as_ref().contains(&p.needle))
        {
            armed.take()
        } else {
            None
        }
    };
    if let Some(p) = taken {
        let _ = p.reached.send(());
        let _ = p.release.await;
    }
}

impl Faults {
    /// Hold the next put to a path containing `needle`: `reached` fires when
    /// it is held, and it is applied once `release` is sent.
    fn pause_put(&self, needle: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        arm(&self.put, needle)
    }

    /// Hold the next read (`get` or `head`) of a path containing `needle`.
    fn pause_get(&self, needle: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        arm(&self.get, needle)
    }

    /// Fail `n` puts to a path containing `needle`, unapplied, after
    /// letting `skip` of them through.
    fn fail_puts(&self, needle: &str, skip: usize, n: usize) {
        *self.fail.lock().unwrap() = Some((needle.to_owned(), skip, n));
    }

    /// Break the next `n` puts to a path containing `needle`, as `how` says.
    fn break_puts(&self, needle: &str, how: Broken, n: usize) {
        *self.broken.lock().unwrap() = Some((needle.to_owned(), how, n));
    }

    /// Fail the next `n` reads of a path containing `needle`.
    fn fail_gets(&self, needle: &str, n: usize) {
        *self.fail_get.lock().unwrap() = Some((needle.to_owned(), n));
    }

    /// Capture one put to a path containing `needle` (after letting `skip`
    /// through), hold until `resume` fires, and return a timeout error without
    /// applying it yet. Call [`Self::apply`] later to make the stalled write
    /// land.
    fn stall_put(
        &self,
        needle: &str,
        skip: usize,
    ) -> (oneshot::Receiver<StalledPut>, oneshot::Sender<()>) {
        let (captured, captured_rx) = oneshot::channel();
        let (resume_tx, resume) = oneshot::channel();
        *self.stall.lock().unwrap() = Some(Stall {
            needle: needle.to_owned(),
            skip,
            captured,
            resume,
        });
        (captured_rx, resume_tx)
    }

    /// Apply a previously stalled put directly to the underlying store.
    async fn apply(&self, req: StalledPut) -> object_store::Result<PutResult> {
        self.inner
            .put_opts(&req.location, req.payload, req.opts)
            .await
    }

    fn take_stall(&self, location: &Path) -> Option<Stall> {
        let mut armed = self.stall.lock().unwrap();
        let s = armed.as_mut()?;
        if !location.as_ref().contains(&s.needle) {
            return None;
        }
        if s.skip > 0 {
            s.skip -= 1;
            return None;
        }
        armed.take()
    }

    fn take_broken(&self, location: &Path) -> Option<Broken> {
        let mut armed = self.broken.lock().unwrap();
        match armed.as_mut() {
            Some((needle, how, n)) if *n > 0 && location.as_ref().contains(needle.as_str()) => {
                *n -= 1;
                Some(*how)
            }
            _ => None,
        }
    }

    fn take_get_failure(&self, location: &Path) -> bool {
        let mut armed = self.fail_get.lock().unwrap();
        match armed.as_mut() {
            Some((needle, n)) if *n > 0 && location.as_ref().contains(needle.as_str()) => {
                *n -= 1;
                true
            }
            _ => false,
        }
    }

    fn take_failure(&self, location: &Path) -> bool {
        let mut armed = self.fail.lock().unwrap();
        match armed.as_mut() {
            Some((needle, skip, n)) if *n > 0 && location.as_ref().contains(needle.as_str()) => {
                if *skip > 0 {
                    *skip -= 1;
                    return false;
                }
                *n -= 1;
                true
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Faults {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Faults({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for Faults {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        hold(&self.put, location).await;
        if let Some(stall) = self.take_stall(location) {
            let _ = stall.captured.send(StalledPut {
                location: location.clone(),
                payload,
                opts,
            });
            let _ = stall.resume.await;
            return Err(object_store::Error::Generic {
                store: "Faults",
                source: "timed out while put was still in flight".into(),
            });
        }
        if self.take_failure(location) {
            return Err(object_store::Error::Generic {
                store: "Faults",
                source: "connection refused before the put was sent".into(),
            });
        }
        match self.take_broken(location) {
            None => self.inner.put_opts(location, payload, opts).await,
            Some(Broken::Applied) => {
                self.inner.put_opts(location, payload, opts).await?;
                Err(object_store::Error::Generic {
                    store: "Faults",
                    source: "connection reset after the put was applied".into(),
                })
            }
            Some(Broken::Lost) => Err(object_store::Error::Precondition {
                path: location.to_string(),
                source: "another writer moved it".into(),
            }),
            Some(Broken::Panic) => panic!("Faults: a put to {location} panics"),
        }
    }
    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }
    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        hold(&self.get, location).await;
        if self.take_get_failure(location) {
            return Err(object_store::Error::Generic {
                store: "Faults",
                source: "connection refused before the read was sent".into(),
            });
        }
        self.inner.get_opts(location, options).await
    }
    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// What the queue reports: merges waiting, batch sizes, lost CAS retries.
#[derive(Debug, Default)]
struct Seen {
    waiting: AtomicUsize,
    batches: Mutex<Vec<usize>>,
    retried: AtomicUsize,
}

impl QueueObserver for Seen {
    fn waiting(&self, _repo: &str, _branch: &str, n: usize) {
        self.waiting.store(n, Ordering::SeqCst);
    }
    fn published(&self, _repo: &str, _branch: &str, merges: usize) {
        self.batches.lock().unwrap().push(merges);
    }
    fn cas_retried(&self, _repo: &str, _branch: &str) {
        self.retried.fetch_add(1, Ordering::SeqCst);
    }
}

impl Seen {
    /// Wait until `n` merges are queued.
    async fn until_waiting(&self, n: usize) {
        for _ in 0..2_000 {
            if self.waiting.load(Ordering::SeqCst) >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("{n} merges never queued");
    }
}

/// A repository on `store` (main unprotected, so tests can write to it), and
/// what its queue reports.
async fn repo(store: Arc<Faults>) -> (Repository, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let opts = RepoOptions {
        queue_observer: Some(seen.clone()),
        // Tests here collect a deleted branch at once (design 0024).
        recovery_window_days: Some(0),
        ..RepoOptions::default()
    };
    let r = Repository::create(store, "", "main", TreeConfig::default(), opts)
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    (r, seen)
}

/// Branch `name` from `from`, with `files` committed on it.
async fn branch(r: &Repository, name: &str, from: &str, files: &[(&str, &str)]) {
    r.create_branch(name, from).await.unwrap();
    for (path, content) in files {
        r.put(name, path, Bytes::from(content.to_string()))
            .await
            .unwrap();
    }
    r.commit(name, name, BTreeMap::new()).await.unwrap();
}

/// Start merging `source` into main.
fn spawn_merge(
    r: &Repository,
    source: &str,
) -> tokio::task::JoinHandle<ledge_rs_core::Result<CommitId>> {
    let (r, source) = (r.clone(), source.to_owned());
    tokio::spawn(async move { r.merge(&source, "main", &MergeOptions::default()).await })
}

/// Merge `held` into main and hold its compare-and-swap; returns the merge
/// and the sender that lets it go.
async fn hold_main(
    store: &Faults,
    r: &Repository,
    held: &str,
) -> (
    tokio::task::JoinHandle<ledge_rs_core::Result<CommitId>>,
    oneshot::Sender<()>,
) {
    let (reached, release) = store.pause_put(MAIN_REF);
    let merge = spawn_merge(r, held);
    reached.await.unwrap();
    (merge, release)
}

/// Merges on main's first-parent chain (newest first).
async fn merges_on_main(r: &Repository) -> Vec<CommitId> {
    r.log("main", 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|(_, c)| c.parents.len() == 2)
        .map(|(id, _)| id)
        .collect()
}

#[tokio::test]
async fn a_compare_and_swap_that_failed_unapplied_is_retried() {
    let store = Arc::new(Faults::default());
    let (r, _) = repo(store.clone()).await;
    branch(&r, "a", "main", &[("a.csv", "a")]).await;
    // The request carrying the branch update never reached the store: the
    // publisher looks, sees the branch where it was, and tries again.
    store.fail_puts(MAIN_REF, 0, 1);
    let id = r
        .merge("a", "main", &MergeOptions::default())
        .await
        .unwrap();
    assert_eq!(r.resolve("main").await.unwrap(), id);
    assert_eq!(merges_on_main(&r).await, vec![id], "published once");
    assert_eq!(r.get("main", "a.csv").await.unwrap().unwrap(), "a");
}

#[tokio::test]
async fn a_store_that_keeps_failing_fails_every_member() {
    let store = Arc::new(Faults::default());
    let (r, seen) = repo(store.clone()).await;
    for b in ["held", "a", "b", "c"] {
        branch(&r, b, "main", &[(&format!("{b}.csv"), b)]).await;
    }
    let (held, release) = hold_main(&store, &r, "held").await;
    let queued: Vec<_> = ["a", "b", "c"].iter().map(|b| spawn_merge(&r, b)).collect();
    seen.until_waiting(3).await;
    // The held merge lands; then every attempt of the next batch fails:
    // each member gets an error, the first the store's own.
    store.fail_puts(MAIN_REF, 1, usize::MAX);
    release.send(()).unwrap();
    let before = held.await.unwrap().unwrap();
    let results: Vec<_> = futures::future::join_all(queued)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    // Every member gets a storage error (#370: all but the first used to
    // get `Io`, a 400 over HTTP).
    assert!(
        results.iter().all(|r| matches!(r, Err(Error::Store(_)))),
        "{results:?}"
    );
    store.fail_puts(MAIN_REF, 0, 0);
    assert_eq!(r.resolve("main").await.unwrap(), before, "nothing moved");
    // The queue keeps working once the store does.
    r.merge("a", "main", &MergeOptions::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_compare_and_swap_lost_to_another_process_is_rebased() {
    let store = Arc::new(Faults::default());
    let (r, seen) = repo(store.clone()).await;
    branch(&r, "held", "main", &[("held.csv", "held")]).await;
    // Another process: its own handle, with its own queue.
    let other = Repository::open(store.clone(), "", RepoOptions::default())
        .await
        .unwrap();
    let (held, release) = hold_main(&store, &r, "held").await;
    other
        .put("main", "other.csv", Bytes::from_static(b"other"))
        .await
        .unwrap();
    other
        .commit("main", "other", BTreeMap::new())
        .await
        .unwrap();
    release.send(()).unwrap();
    let id = held.await.unwrap().unwrap();
    assert!(
        seen.retried.load(Ordering::SeqCst) >= 1,
        "the CAS lost once"
    );
    assert_eq!(r.resolve("main").await.unwrap(), id);
    assert_eq!(r.get("main", "held.csv").await.unwrap().unwrap(), "held");
    assert_eq!(r.get("main", "other.csv").await.unwrap().unwrap(), "other");
}

#[tokio::test]
async fn a_destination_dirtied_while_merges_wait_fails_them() {
    let store = Arc::new(Faults::default());
    let (r, seen) = repo(store.clone()).await;
    branch(&r, "held", "main", &[("held.csv", "held")]).await;
    branch(&r, "a", "main", &[("a.csv", "a")]).await;
    let (held, release) = hold_main(&store, &r, "held").await;
    // Prepared on a clean main, then main gets an uncommitted write.
    let a = spawn_merge(&r, "a");
    seen.until_waiting(1).await;
    r.put("main", "wip.csv", Bytes::from_static(b"wip"))
        .await
        .unwrap();
    release.send(()).unwrap();
    let _ = held.await.unwrap(); // it may have checked before the write
    assert!(
        matches!(a.await.unwrap(), Err(Error::DestinationDirty(b)) if b == "main"),
        "the waiting merge sees the dirty destination"
    );
    assert!(r.get("main", "a.csv").await.unwrap().is_none());
}

#[tokio::test]
async fn an_earlier_member_that_brought_in_part_of_a_source() {
    let store = Arc::new(Faults::default());
    let (r, seen) = repo(store.clone()).await;
    branch(&r, "held", "main", &[("held.csv", "held")]).await;
    branch(&r, "a", "main", &[("a.csv", "a"), ("shared.csv", "from a")]).await;
    // b starts from a and adds its own commit: merging a brings part of b.
    branch(&r, "b", "a", &[("b.csv", "b"), ("shared.csv", "from b")]).await;
    let (held, release) = hold_main(&store, &r, "held").await;
    let a = spawn_merge(&r, "a");
    seen.until_waiting(1).await;
    let b = spawn_merge(&r, "b");
    seen.until_waiting(2).await;
    release.send(()).unwrap();
    held.await.unwrap().unwrap();
    let (a, b) = (a.await.unwrap().unwrap(), b.await.unwrap().unwrap());
    assert!(
        seen.batches.lock().unwrap().contains(&2),
        "a and b published together: {:?}",
        seen.batches.lock().unwrap()
    );
    let c = r.commit_info(b).await.unwrap();
    assert_eq!(c.parents[0], a, "b's merge is built on a's");
    // Its tree is what merging b alone onto a's merge gives.
    r.create_branch("check", &a.to_string()).await.unwrap();
    let alone = r
        .merge("b", "check", &MergeOptions::default())
        .await
        .unwrap();
    assert_eq!(r.commit_info(alone).await.unwrap().tree, c.tree);
    assert_eq!(
        r.get("main", "shared.csv").await.unwrap().unwrap(),
        "from b"
    );
}

#[tokio::test]
async fn a_batch_with_a_collected_source_is_backed_out_and_the_rest_requeued() {
    let store = Arc::new(Faults::default());
    let (r, seen) = repo(store.clone()).await;
    branch(&r, "held", "main", &[("held.csv", "held")]).await;
    branch(&r, "n", "main", &[("n.csv", "n")]).await;
    // An orphan: a commit whose only ref is gone, with data only it uses.
    branch(&r, "tmp", "main", &[("orphan.csv", "precious")]).await;
    let orphan = r.resolve("tmp").await.unwrap();
    r.delete_branch("tmp").await.unwrap();

    let (held, release) = hold_main(&store, &r, "held").await;
    // The next batch: the orphan, an ordinary merge, and "held" again
    // (prepared before the first landed, so building it finds nothing to do).
    let o = spawn_merge(&r, &orphan.to_string());
    seen.until_waiting(1).await;
    let n = spawn_merge(&r, "n");
    seen.until_waiting(2).await;
    let again = spawn_merge(&r, "held");
    seen.until_waiting(3).await;
    // Hold that batch's compare-and-swap too, and run GC meanwhile: it
    // retires the orphan and deletes its data.
    let (reached, release_batch) = store.pause_put(MAIN_REF);
    release.send(()).unwrap();
    let first = held.await.unwrap().unwrap();
    reached.await.unwrap();
    let gc = r
        .gc(GcOptions {
            grace: Duration::ZERO,
            dry_run: false,
        })
        .await
        .unwrap();
    // The orphan, and the batch's own unpublished commits that hold its data.
    assert!(gc.commits_retired >= 1 && gc.data_deleted == 1, "{gc:?}");
    release_batch.send(()).unwrap();

    assert!(
        matches!(o.await.unwrap(), Err(Error::CommitCollected(id)) if id == orphan),
        "the collected source fails"
    );
    assert!(
        matches!(again.await.unwrap(), Err(Error::NothingToMerge(_))),
        "the member that failed to build keeps its own error"
    );
    let n = n.await.unwrap().unwrap();
    // The batch was moved back, then the ordinary merge went again alone.
    let merges = merges_on_main(&r).await;
    assert_eq!(merges, vec![n, first], "{merges:?}");
    assert_eq!(r.commit_info(n).await.unwrap().parents[0], first);
    assert!(r.get("main", "orphan.csv").await.unwrap().is_none());
    for (path, _) in r.list("main", "").await.unwrap() {
        r.get("main", &path).await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn a_batch_the_branch_moved_past_stays_and_its_collected_source_fails() {
    // Design 0016's narrow window: GC collects a source while its batch
    // publishes, and another process moves the branch before the publisher
    // can move it back. The batch stays; the collected source still fails.
    let store = Arc::new(Faults::default());
    let (r, seen) = repo(store.clone()).await;
    let other = Repository::open(store.clone(), "", RepoOptions::default())
        .await
        .unwrap();
    branch(&r, "held", "main", &[("held.csv", "held")]).await;
    branch(&r, "n", "main", &[("n.csv", "n")]).await;
    branch(&r, "tmp", "main", &[("orphan.csv", "precious")]).await;
    let orphan = r.resolve("tmp").await.unwrap();
    r.delete_branch("tmp").await.unwrap();

    let (held, release) = hold_main(&store, &r, "held").await;
    let o = spawn_merge(&r, &orphan.to_string());
    seen.until_waiting(1).await;
    let n = spawn_merge(&r, "n");
    seen.until_waiting(2).await;
    let (reached, release_batch) = store.pause_put(MAIN_REF);
    release.send(()).unwrap();
    held.await.unwrap().unwrap();
    reached.await.unwrap();
    let gc = r
        .gc(GcOptions {
            grace: Duration::ZERO,
            dry_run: false,
        })
        .await
        .unwrap();
    assert_eq!(gc.data_deleted, 1, "{gc:?}");
    // The batch lands; hold its re-check of the orphan, and move main.
    let hex = orphan.to_string();
    let (checking, release_check) = store.pause_get(&format!("retired/{}/{hex}", &hex[..2]));
    release_batch.send(()).unwrap();
    checking.await.unwrap();
    other
        .put("main", "other.csv", Bytes::from_static(b"other"))
        .await
        .unwrap();
    other
        .commit("main", "other", BTreeMap::new())
        .await
        .unwrap();
    release_check.send(()).unwrap();

    assert!(
        matches!(o.await.unwrap(), Err(Error::CommitCollected(id)) if id == orphan),
        "the collected source fails"
    );
    let n = n.await.unwrap().unwrap();
    let merges = merges_on_main(&r).await;
    assert_eq!(merges.len(), 3, "held's, the orphan's and n's: {merges:?}");
    assert!(merges.contains(&n));
    assert_eq!(r.get("main", "other.csv").await.unwrap().unwrap(), "other");
}

#[tokio::test]
async fn a_batch_that_lost_every_compare_and_swap_answers_concurrent_update_to_all() {
    let store = Arc::new(Faults::default());
    let (r, seen) = repo(store.clone()).await;
    for b in ["held", "a", "b", "c"] {
        branch(&r, b, "main", &[(&format!("{b}.csv"), b)]).await;
    }
    let (held, release) = hold_main(&store, &r, "held").await;
    let queued: Vec<_> = ["a", "b", "c"].iter().map(|b| spawn_merge(&r, b)).collect();
    seen.until_waiting(3).await;
    // The held CAS too: every attempt loses, so nothing ran, for anyone.
    store.break_puts(MAIN_REF, Broken::Lost, usize::MAX);
    release.send(()).unwrap();
    assert!(matches!(
        held.await.unwrap(),
        Err(Error::ConcurrentUpdate(_))
    ));
    for q in queued {
        let res = q.await.unwrap();
        assert!(
            matches!(res, Err(Error::ConcurrentUpdate(_))),
            "#370: every member promises nothing ran: {res:?}"
        );
    }
    store.break_puts(MAIN_REF, Broken::Lost, 0);
    r.merge("a", "main", &MergeOptions::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_publisher_that_panics_promises_nothing_and_the_queue_goes_on() {
    let store = Arc::new(Faults::default());
    let (r, _) = repo(store.clone()).await;
    branch(&r, "a", "main", &[("a.csv", "a")]).await;
    branch(&r, "b", "main", &[("b.csv", "b")]).await;
    store.break_puts(MAIN_REF, Broken::Panic, 1);
    let res = r.merge("a", "main", &MergeOptions::default()).await;
    // Not `ConcurrentUpdate` ("nothing ran"): the batch may have landed.
    assert!(matches!(res, Err(Error::Store(_))), "{res:?}");
    r.merge("b", "main", &MergeOptions::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_landed_compare_and_swap_that_could_not_be_checked_is_a_success() {
    let store = Arc::new(Faults::default());
    let (r, _) = repo(store.clone()).await;
    branch(&r, "a", "main", &[("a.csv", "a")]).await;
    let (reached, release) = store.pause_put(MAIN_REF);
    let merge = spawn_merge(&r, "a");
    reached.await.unwrap();
    // The CAS lands but reports an error, and the read that checks it fails.
    store.break_puts(MAIN_REF, Broken::Applied, 1);
    store.fail_gets(MAIN_REF, 1);
    release.send(()).unwrap();
    let id = merge.await.unwrap();
    // It used to be `nothing-to-merge`: the retry found its own commit.
    let id = id.unwrap();
    assert_eq!(r.resolve("main").await.unwrap(), id);
    assert_eq!(merges_on_main(&r).await, vec![id], "published once");
}

#[tokio::test]
async fn a_batch_found_past_its_tip_is_never_moved_back() {
    // GC collects the batch's source just before its CAS, which lands but
    // reports an error; while the publisher checks, another process
    // commits on top.
    // Moving back would drop that commit: the batch stays, and the
    // collected source fails (#370).
    let store = Arc::new(Faults::default());
    let (r, _) = repo(store.clone()).await;
    let other = Repository::open(store.clone(), "", RepoOptions::default())
        .await
        .unwrap();
    branch(&r, "tmp", "main", &[("orphan.csv", "precious")]).await;
    let orphan = r.resolve("tmp").await.unwrap();
    r.delete_branch("tmp").await.unwrap();

    let (reached, release) = store.pause_put(MAIN_REF);
    let merge = spawn_merge(&r, &orphan.to_string());
    reached.await.unwrap();
    // GC runs before the CAS lands, so it collects the orphan.
    let gc = r
        .gc(GcOptions {
            grace: Duration::ZERO,
            dry_run: false,
        })
        .await
        .unwrap();
    assert_eq!(gc.data_deleted, 1, "{gc:?}");
    store.break_puts(MAIN_REF, Broken::Applied, 1);
    let (checking, release_check) = store.pause_get(MAIN_REF);
    release.send(()).unwrap();
    checking.await.unwrap();
    other
        .put("main", "other.csv", Bytes::from_static(b"other"))
        .await
        .unwrap();
    other
        .commit("main", "other", BTreeMap::new())
        .await
        .unwrap();
    let theirs = other.resolve("main").await.unwrap();
    release_check.send(()).unwrap();

    assert!(
        matches!(merge.await.unwrap(), Err(Error::CommitCollected(id)) if id == orphan),
        "the collected source fails"
    );
    assert_eq!(
        r.resolve("main").await.unwrap(),
        theirs,
        "the other process's commit is still main's head"
    );
    assert_eq!(r.get("main", "other.csv").await.unwrap().unwrap(), "other");
}

#[tokio::test]
async fn a_stalled_compare_and_swap_that_lands_during_the_retry_is_a_success() {
    let store = Arc::new(Faults::default());
    let (r, seen) = repo(store.clone()).await;
    for b in ["held", "a", "b"] {
        branch(&r, b, "main", &[(&format!("{b}.csv"), b)]).await;
    }
    let (held, release) = hold_main(&store, &r, "held").await;
    let a = spawn_merge(&r, "a");
    seen.until_waiting(1).await;
    let b = spawn_merge(&r, "b");
    seen.until_waiting(2).await;

    // Skip `held`'s CAS, then stall the `[a, b]` batch's first CAS: it returns
    // a timeout error while still in flight, so the immediate check sees the
    // old head (`first`).
    let (stalled, resume_stalled) = store.stall_put(MAIN_REF, 1);
    release.send(()).unwrap();
    let first = held.await.unwrap().unwrap();
    let req = stalled.await.unwrap();

    // Pause the retry's CAS, then let the stalled attempt report its timeout.
    let (retry_cas, release_retry_cas) = store.pause_put(MAIN_REF);
    resume_stalled.send(()).unwrap();
    retry_cas.await.unwrap();

    // Now the stalled first CAS arrives and lands before the retry's CAS runs.
    store.apply(req).await.unwrap();
    release_retry_cas.send(()).unwrap();

    let id_a = a.await.unwrap().unwrap();
    let id_b = b.await.unwrap().unwrap();
    assert_eq!(merges_on_main(&r).await, vec![id_b, id_a, first]);
    assert_eq!(r.get("main", "a.csv").await.unwrap().unwrap(), "a");
    assert_eq!(r.get("main", "b.csv").await.unwrap().unwrap(), "b");
}

#[tokio::test]
async fn a_stalled_compare_and_swap_that_lands_with_another_commit_on_top_is_a_success() {
    let store = Arc::new(Faults::default());
    let (r, seen) = repo(store.clone()).await;
    let other = Repository::open(store.clone(), "", RepoOptions::default())
        .await
        .unwrap();
    for b in ["held", "a", "b"] {
        branch(&r, b, "main", &[(&format!("{b}.csv"), b)]).await;
    }
    let (held, release) = hold_main(&store, &r, "held").await;
    let a = spawn_merge(&r, "a");
    seen.until_waiting(1).await;
    let b = spawn_merge(&r, "b");
    seen.until_waiting(2).await;

    let (stalled, resume_stalled) = store.stall_put(MAIN_REF, 1);
    release.send(()).unwrap();
    let first = held.await.unwrap().unwrap();
    let req = stalled.await.unwrap();

    let (retry_cas, release_retry_cas) = store.pause_put(MAIN_REF);
    resume_stalled.send(()).unwrap();
    retry_cas.await.unwrap();

    // The stalled CAS lands, and another process commits on top before the
    // retry loses its CAS and re-reads the branch.
    store.apply(req).await.unwrap();
    other
        .put("main", "other.csv", Bytes::from_static(b"other"))
        .await
        .unwrap();
    other
        .commit("main", "other", BTreeMap::new())
        .await
        .unwrap();
    release_retry_cas.send(()).unwrap();

    let id_a = a.await.unwrap().unwrap();
    let id_b = b.await.unwrap().unwrap();
    assert_eq!(merges_on_main(&r).await, vec![id_b, id_a, first]);
    assert_eq!(r.get("main", "a.csv").await.unwrap().unwrap(), "a");
    assert_eq!(r.get("main", "b.csv").await.unwrap().unwrap(), "b");
    assert_eq!(r.get("main", "other.csv").await.unwrap().unwrap(), "other");
}
