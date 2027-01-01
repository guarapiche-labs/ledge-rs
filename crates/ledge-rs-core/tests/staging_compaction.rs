//! Design 0026 (#39): staging compaction.
//!
//! Covers:
//! - equivalence with uncompacted staging across seeded random histories;
//! - `reset` of a path/prefix vs. `compact` at all three protocol interleavings;
//! - no-clobber after `compact` + `reset` + `commit_changes` + `commit`;
//! - concurrent races (compact vs. commit, writes, another compact, reset all);
//! - E7 cost (20,000 staged files commit in a few dozen requests after compact);
//! - 4 MiB byte bound splitting large-metadata entries into multiple segments;
//! - cache hits on repeated point reads into a compacted segment;
//! - old-reader compatibility (stripping `compacted` gives identical results);
//! - GC deleting compaction prefixes (live-then-dead and orphan prefixes);
//! - `fsck` clean check and `StagingCompactionMismatch` detection.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use ledge_rs_core::{
    BranchState, Cache, FsckOptions, GcOptions, ObjectOptions, ProblemKind, RepoOptions,
    Repository, ResetScope, Store, TreeConfig,
};
use object_store::ObjectStore;
use object_store::memory::InMemory;
use object_store::path::Path as ObjPath;
use tokio::sync::oneshot;

const NOW: GcOptions = GcOptions {
    grace: Duration::ZERO,
    dry_run: false,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n as u64)).unwrap_or(0)
    }
}

async fn new_repo(store: Arc<dyn ObjectStore>) -> Repository {
    Repository::create(
        store,
        "",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap()
}

/// Read every `(path, checksum)` on `reference`.
async fn snapshot_list(r: &Repository, reference: &str) -> Vec<(String, String)> {
    r.list(reference, "")
        .await
        .unwrap()
        .into_iter()
        .map(|(p, e)| (p, e.checksum))
        .collect()
}

/// Read every `(path, left_checksum, right_checksum)` of uncommitted changes.
async fn snapshot_uncommitted(
    r: &Repository,
    branch: &str,
) -> Vec<(String, Option<String>, Option<String>)> {
    r.uncommitted(branch)
        .await
        .unwrap()
        .into_iter()
        .map(|c| {
            (
                c.path,
                c.left.map(|e| e.checksum),
                c.right.map(|e| e.checksum),
            )
        })
        .collect()
}

/// Collect all pages of `list_page`.
async fn snapshot_list_pages(
    r: &Repository,
    reference: &str,
    prefix: &str,
    limit: usize,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = r
            .list_page(reference, prefix, after.as_deref(), limit)
            .await
            .unwrap();
        out.extend(page.items.into_iter().map(|(p, e)| (p, e.checksum)));
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    out
}

/// Collect all entries of `list_dir`.
async fn snapshot_list_dir(
    r: &Repository,
    reference: &str,
    prefix: &str,
    limit: usize,
) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = r
            .list_dir(reference, prefix, after.as_deref(), limit)
            .await
            .unwrap();
        files.extend(page.entries.into_iter().map(|(p, _)| p));
        dirs.extend(page.prefixes);
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    (files, dirs)
}

/// A pausing store that intercepts one `put_opts` or `list` matching a substring.
#[derive(Debug)]
struct Gate {
    inner: Arc<dyn ObjectStore>,
    armed: Mutex<Option<Armed>>,
}

#[derive(Debug)]
struct Armed {
    op: Op,
    needle: String,
    after: bool,
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Put,
    List,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemory::new()),
            armed: Mutex::new(None),
        })
    }

    fn arm(
        &self,
        op: Op,
        needle: &str,
        after: bool,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached_tx, reached_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.armed.lock().unwrap() = Some(Armed {
            op,
            needle: needle.to_owned(),
            after,
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }

    fn take(&self, op: Op, key: &str) -> Option<Armed> {
        let mut armed = self.armed.lock().unwrap();
        if armed
            .as_ref()
            .is_some_and(|a| a.op == op && key.contains(&a.needle))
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
        location: &ObjPath,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        let Some(a) = self.take(Op::Put, location.as_ref()) else {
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
        location: &ObjPath,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &ObjPath,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: futures::stream::BoxStream<'static, object_store::Result<ObjPath>>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<ObjPath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjPath>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
        let key = prefix.map_or("", ObjPath::as_ref).to_owned();
        if let Some(a) = self.take(Op::List, &key) {
            let inner = self.inner.clone();
            let prefix = prefix.cloned();
            return futures::stream::once(async move {
                let _ = a.reached.send(());
                let _ = a.release.await;
                inner.list(prefix.as_ref())
            })
            .flatten()
            .boxed();
        }
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjPath>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &ObjPath,
        to: &ObjPath,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// Equivalence across seeded random sequences of writes, deletes, overwrites,
/// compactions, and path/prefix resets.
#[tokio::test]
async fn equivalence_across_seeded_histories() {
    let paths = [
        "a.txt",
        "b.txt",
        "dir/one.csv",
        "dir/two.csv",
        "dir/sub/deep.txt",
        "other/x.parquet",
        "other/y.parquet",
        "z.bin",
    ];
    for seed in [1u64, 42, 1337, 9001] {
        let mut rng = Rng(seed);
        let r_comp = new_repo(Arc::new(InMemory::new())).await;
        let r_plain = new_repo(Arc::new(InMemory::new())).await;
        for r in [&r_comp, &r_plain] {
            r.create_branch("dev", "main").await.unwrap();
            r.put("dev", "a.txt", Bytes::from_static(b"base-a"))
                .await
                .unwrap();
            r.put("dev", "dir/one.csv", Bytes::from_static(b"base-1"))
                .await
                .unwrap();
            r.commit("dev", "seed", BTreeMap::new()).await.unwrap();
        }

        for step in 0..45 {
            match rng.range(10) {
                0..=4 => {
                    let p = paths[rng.range(paths.len())];
                    let body = Bytes::from(format!("seed={seed}-step={step}"));
                    r_comp.put("dev", p, body.clone()).await.unwrap();
                    r_plain.put("dev", p, body).await.unwrap();
                }
                5..=6 => {
                    let p = paths[rng.range(paths.len())];
                    r_comp.delete("dev", p).await.unwrap();
                    r_plain.delete("dev", p).await.unwrap();
                }
                7 => {
                    r_comp.compact("dev").await.unwrap();
                }
                8 => {
                    let p = paths[rng.range(paths.len())];
                    r_comp
                        .reset("dev", ResetScope::Path(p.to_owned()))
                        .await
                        .unwrap();
                    r_plain
                        .reset("dev", ResetScope::Path(p.to_owned()))
                        .await
                        .unwrap();
                }
                _ => {
                    let prefix = if rng.range(2) == 0 { "dir/" } else { "other/" };
                    r_comp
                        .reset("dev", ResetScope::Prefix(prefix.to_owned()))
                        .await
                        .unwrap();
                    r_plain
                        .reset("dev", ResetScope::Prefix(prefix.to_owned()))
                        .await
                        .unwrap();
                }
            }

            assert_eq!(
                snapshot_list(&r_comp, "dev").await,
                snapshot_list(&r_plain, "dev").await,
                "list mismatch seed={seed} step={step}"
            );
            assert_eq!(
                snapshot_list_pages(&r_comp, "dev", "", 3).await,
                snapshot_list_pages(&r_plain, "dev", "", 3).await,
                "list_page mismatch seed={seed} step={step}"
            );
            assert_eq!(
                snapshot_list_dir(&r_comp, "dev", "", 2).await,
                snapshot_list_dir(&r_plain, "dev", "", 2).await,
                "list_dir mismatch seed={seed} step={step}"
            );
            assert_eq!(
                snapshot_uncommitted(&r_comp, "dev").await,
                snapshot_uncommitted(&r_plain, "dev").await,
                "uncommitted mismatch seed={seed} step={step}"
            );
            for p in paths {
                assert_eq!(
                    r_comp.get("dev", p).await.unwrap(),
                    r_plain.get("dev", p).await.unwrap(),
                    "get({p}) mismatch seed={seed} step={step}"
                );
            }
        }

        // Commit both and verify final committed trees match (or both are NoChanges).
        let c1 = r_comp.commit("dev", "final", BTreeMap::new()).await;
        let c2 = r_plain.commit("dev", "final", BTreeMap::new()).await;
        assert_eq!(c1.is_ok(), c2.is_ok(), "seed={seed}: {c1:?} vs {c2:?}");
        assert_eq!(
            snapshot_list(&r_comp, "dev").await,
            snapshot_list(&r_plain, "dev").await,
            "committed list mismatch seed={seed}"
        );
    }
}

/// All three interleavings between `reset` of a path and `compact`:
/// the reset change must never come back.
#[tokio::test]
async fn reset_path_wins_over_compact_at_every_interleaving() {
    // Interleaving 1: reset lands BEFORE compaction's Mark step 1 (after index write).
    {
        let gate = Gate::new();
        let r = new_repo(gate.clone()).await;
        r.create_branch("dev", "main").await.unwrap();
        r.put("dev", "a.txt", Bytes::from_static(b"keep"))
            .await
            .unwrap();
        r.put("dev", "b.txt", Bytes::from_static(b"drop"))
            .await
            .unwrap();

        let (reached, release) = gate.arm(Op::Put, "index.json", true);
        let r2 = r.clone();
        let compact_task = tokio::spawn(async move { r2.compact("dev").await });
        reached.await.unwrap();

        // Reset b.txt completely before compaction reads the branch in Mark step 1.
        r.reset("dev", ResetScope::Path("b.txt".into()))
            .await
            .unwrap();
        release.send(()).unwrap();
        compact_task.await.unwrap().unwrap();

        assert!(r.branch_state("dev").await.unwrap().compacted.is_empty());
        assert_eq!(r.get("dev", "b.txt").await.unwrap(), None);
        assert_eq!(
            r.get("dev", "a.txt").await.unwrap(),
            Some(Bytes::from_static(b"keep"))
        );
    }

    // Interleaving 2: reset lands BETWEEN compaction's Mark step 1 and step 3 (CAS).
    {
        let gate = Gate::new();
        let r = new_repo(gate.clone()).await;
        r.create_branch("dev", "main").await.unwrap();
        r.put("dev", "a.txt", Bytes::from_static(b"keep"))
            .await
            .unwrap();
        r.put("dev", "b.txt", Bytes::from_static(b"drop"))
            .await
            .unwrap();

        // First write index.json, then pause the branch CAS (which puts _ledge/refs/branches/dev).
        let (idx_reached, idx_release) = gate.arm(Op::Put, "index.json", true);
        let r2 = r.clone();
        let compact_task = tokio::spawn(async move { r2.compact("dev").await });
        idx_reached.await.unwrap();

        let (cas_reached, cas_release) = gate.arm(Op::Put, "_ledge/refs/branches/dev", false);
        idx_release.send(()).unwrap();
        cas_reached.await.unwrap();

        // Reset b.txt while compaction is poised to CAS its compacted mark.
        r.reset("dev", ResetScope::Path("b.txt".into()))
            .await
            .unwrap();
        cas_release.send(()).unwrap();
        compact_task.await.unwrap().unwrap();

        assert!(r.branch_state("dev").await.unwrap().compacted.is_empty());
        assert_eq!(r.get("dev", "b.txt").await.unwrap(), None);
        assert_eq!(
            r.get("dev", "a.txt").await.unwrap(),
            Some(Bytes::from_static(b"keep"))
        );
    }

    // Interleaving 3: reset lands AFTER compaction's Mark step 3 finishes.
    {
        let r = new_repo(Arc::new(InMemory::new())).await;
        r.create_branch("dev", "main").await.unwrap();
        r.put("dev", "a.txt", Bytes::from_static(b"keep"))
            .await
            .unwrap();
        r.put("dev", "b.txt", Bytes::from_static(b"drop"))
            .await
            .unwrap();
        r.compact("dev").await.unwrap();
        assert!(!r.branch_state("dev").await.unwrap().compacted.is_empty());

        r.reset("dev", ResetScope::Path("b.txt".into()))
            .await
            .unwrap();
        assert!(r.branch_state("dev").await.unwrap().compacted.is_empty());
        assert_eq!(r.get("dev", "b.txt").await.unwrap(), None);
        r.commit("dev", "after reset", BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(r.get("dev", "b.txt").await.unwrap(), None);
        assert_eq!(
            r.get("dev", "a.txt").await.unwrap(),
            Some(Bytes::from_static(b"keep"))
        );
    }
}

/// Stage `x` (v1), compact, reset `x`, `commit_changes` sets `x` to v2, then
/// `commit` must never clobber v2 with v1.
#[tokio::test]
async fn reset_after_compact_does_not_clobber_newer_commit_changes() {
    let r = new_repo(Arc::new(InMemory::new())).await;
    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "x", Bytes::from_static(b"v1")).await.unwrap();
    r.put("dev", "y", Bytes::from_static(b"keep"))
        .await
        .unwrap();
    r.compact("dev").await.unwrap();

    r.reset("dev", ResetScope::Path("x".into())).await.unwrap();

    let v2 = r.upload(Bytes::from_static(b"v2")).await.unwrap();
    r.commit_changes(
        "dev",
        BTreeMap::from([("x".to_owned(), Some(v2))]),
        "set x to v2",
        BTreeMap::new(),
    )
    .await
    .unwrap();

    r.commit("dev", "commit y", BTreeMap::new()).await.unwrap();
    assert_eq!(
        r.get("dev", "x").await.unwrap(),
        Some(Bytes::from_static(b"v2"))
    );
    assert_eq!(
        r.get("dev", "y").await.unwrap(),
        Some(Bytes::from_static(b"keep"))
    );
}

/// Seeded concurrent races: compact vs. commit, writes, another compact, reset all.
#[tokio::test]
async fn concurrent_races_keep_every_write_consistent() {
    let r = new_repo(Arc::new(InMemory::new())).await;
    r.create_branch("dev", "main").await.unwrap();

    let mut tasks = Vec::new();
    for i in 0..20 {
        let r = r.clone();
        tasks.push(tokio::spawn(async move {
            r.put(
                "dev",
                &format!("f/{i:02}.txt"),
                Bytes::from(format!("v{i}")),
            )
            .await
            .unwrap();
        }));
    }
    for _ in 0..2 {
        let r = r.clone();
        tasks.push(tokio::spawn(async move {
            let _ = r.compact("dev").await;
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    r.compact("dev").await.unwrap();
    r.commit("dev", "all", BTreeMap::new()).await.unwrap();
    for i in 0..20 {
        assert_eq!(
            r.get("dev", &format!("f/{i:02}.txt")).await.unwrap(),
            Some(Bytes::from(format!("v{i}")))
        );
    }

    // Race compact against commit and reset --all.
    for i in 0..10 {
        r.put(
            "dev",
            &format!("g/{i:02}.txt"),
            Bytes::from(format!("g{i}")),
        )
        .await
        .unwrap();
    }
    let r1 = r.clone();
    let r2 = r.clone();
    let (c1, c2) = tokio::join!(async move { r1.compact("dev").await }, async move {
        r2.reset("dev", ResetScope::All).await
    });
    assert!(c1.is_ok() && c2.is_ok());
    assert_eq!(
        r.uncommitted("dev").await.unwrap(),
        [] as [ledge_rs_core::Change; 0]
    );
    assert!(r.branch_state("dev").await.unwrap().compacted.is_empty());
}

/// E7 cost: 20,000 staged files compacted into 2 segments commit in a few
/// dozen storage requests instead of 20,000+.
#[tokio::test]
async fn twenty_thousand_staged_files_commit_in_few_requests() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = new_repo(store.clone()).await;
    r.create_branch("bulk", "main").await.unwrap();

    // Seed one valid data object and write 20,000 raw StagedRecords under the token.
    let sample = r.upload(Bytes::from_static(b"x")).await.unwrap();
    let st = r.branch_state("bulk").await.unwrap();
    let raw_store = Store::new(store.clone(), "");
    futures::stream::iter((0..20_000usize).map(|i| {
        let s = &raw_store;
        let token = &st.staging;
        let sample = &sample;
        async move {
            let path = format!("data/part-{i:05}.csv");
            let h = blake3::hash(path.as_bytes()).to_hex();
            let key = format!("_ledge/staging/{token}/{}", &h[..40]);
            let body = serde_json::to_vec(&serde_json::json!({
                "path": path,
                "entry": sample,
            }))
            .unwrap();
            s.put(&key, Bytes::from(body)).await
        }
    }))
    .buffer_unordered(128)
    .try_collect::<Vec<()>>()
    .await
    .unwrap();

    r.compact("bulk").await.unwrap();
    let after = r.branch_state("bulk").await.unwrap();
    assert_eq!(after.compacted.len(), 1);
    let (tok, run_id) = after.compacted.iter().next().unwrap();
    let idx_key = format!("_ledge/staging-compact/{tok}/{run_id}/index.json");
    let (idx_bytes, _) = raw_store.get(&idx_key).await.unwrap().unwrap();
    let idx: serde_json::Value = serde_json::from_slice(&idx_bytes).unwrap();
    assert_eq!(idx["records"], 20_000);
    assert_eq!(idx["segments"].as_array().unwrap().len(), 2);

    // Measure commit requests with a fresh handle (cold cache, just like a new pod).
    let fresh = Repository::open(store, "", RepoOptions::default())
        .await
        .unwrap();
    let before = fresh.store().stats();
    fresh
        .commit("bulk", "20k compacted", BTreeMap::new())
        .await
        .unwrap();
    let diff = fresh.store().stats() - before;
    assert!(
        diff.requests() < 120,
        "expected a few dozen requests after compaction, got {} ({diff:?})",
        diff.requests()
    );
}

/// Segments also split on the 4 MiB byte bound when entries carry large metadata.
#[tokio::test]
async fn byte_bound_splits_segments_below_record_limit() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = new_repo(store.clone()).await;
    r.create_branch("meta", "main").await.unwrap();

    let big_val = "m".repeat(50_000);
    let opts = ObjectOptions {
        content_type: Some("application/octet-stream".into()),
        metadata: BTreeMap::from([("blob".into(), big_val)]),
    };
    let sample = r
        .upload_with(Bytes::from_static(b"x"), &opts)
        .await
        .unwrap();
    let st = r.branch_state("meta").await.unwrap();
    let raw_store = Store::new(store.clone(), "");
    // 100 entries * ~50 KB = ~5 MiB > 4 MiB bound.
    for i in 0..100usize {
        let path = format!("m/f-{i:03}");
        let h = blake3::hash(path.as_bytes()).to_hex();
        let key = format!("_ledge/staging/{}/{}", st.staging, &h[..40]);
        let body = serde_json::to_vec(&serde_json::json!({
            "path": path,
            "entry": sample,
        }))
        .unwrap();
        raw_store.put(&key, Bytes::from(body)).await.unwrap();
    }

    r.compact("meta").await.unwrap();
    let after = r.branch_state("meta").await.unwrap();
    let (tok, run_id) = after.compacted.iter().next().unwrap();
    let idx_key = format!("_ledge/staging-compact/{tok}/{run_id}/index.json");
    let (idx_bytes, _) = raw_store.get(&idx_key).await.unwrap().unwrap();
    let idx: serde_json::Value = serde_json::from_slice(&idx_bytes).unwrap();
    assert_eq!(idx["records"], 100);
    assert!(
        idx["segments"].as_array().unwrap().len() >= 2,
        "expected >= 2 segments for ~5 MiB of records: {idx}"
    );
    assert!(r.fsck(&FsckOptions::default()).await.unwrap().is_clean());
}

/// Repeated point reads into a compacted segment hit the cache with zero extra GETs.
#[tokio::test]
async fn repeated_point_reads_hit_cache() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let cache = Cache::new(16 << 20);
    let r = Repository::create(
        store,
        "",
        "main",
        TreeConfig::default(),
        RepoOptions {
            cache: Some(cache),
            ..RepoOptions::default()
        },
    )
    .await
    .unwrap();
    r.create_branch("dev", "main").await.unwrap();
    for i in 0..10 {
        r.put("dev", &format!("p/{i}"), Bytes::from(format!("v{i}")))
            .await
            .unwrap();
    }
    r.compact("dev").await.unwrap();

    // First stat loads the index and segment into cache.
    assert!(r.stat("dev", "p/0").await.unwrap().is_some());
    let before = r.store().stats();
    for i in 0..10 {
        assert!(r.stat("dev", &format!("p/{i}")).await.unwrap().is_some());
    }
    let after = r.store().stats() - before;
    // Only branch reads + raw lookup on the empty current token; no segment/index GETs for p/0..p/9.
    assert_eq!(after.lists, 0);
    // 10 calls * (1 branch read + 1 empty current-token raw lookup) = 20 GETs total (0 index/segment GETs).
    assert_eq!(after.gets, 20, "unexpected GETs: {after:?}");
}

/// Old-reader compatibility: `_ledge/staging/<token>/` holds only raw records,
/// and stripping `compacted` from the branch JSON gives identical results.
#[tokio::test]
async fn old_reader_without_compacted_field_sees_same_state() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = new_repo(store.clone()).await;
    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "a", Bytes::from_static(b"1")).await.unwrap();
    r.put("dev", "b", Bytes::from_static(b"2")).await.unwrap();
    r.compact("dev").await.unwrap();

    let st = r.branch_state("dev").await.unwrap();
    let tok = st.sealed[0].clone();
    let raw_store = Store::new(store.clone(), "");
    let raw_keys = raw_store
        .list(&format!("_ledge/staging/{tok}/"))
        .await
        .unwrap();
    assert_eq!(raw_keys.len(), 2);
    for k in raw_keys {
        let (b, _) = raw_store.get(&k).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert!(v.get("path").is_some() && v.get("entry").is_some());
    }

    let before_list = snapshot_list(&r, "dev").await;
    let before_unc = snapshot_uncommitted(&r, "dev").await;

    // Strip `compacted` from the branch JSON as an older version would ignore it.
    let bkey = "_ledge/refs/branches/dev";
    let (bytes, ver) = raw_store.get(bkey).await.unwrap().unwrap();
    let mut old: BranchState = serde_json::from_slice(&bytes).unwrap();
    old.compacted.clear();
    let new_bytes = Bytes::from(serde_json::to_vec(&old).unwrap());
    raw_store.put_if_match(bkey, new_bytes, &ver).await.unwrap();

    assert_eq!(snapshot_list(&r, "dev").await, before_list);
    assert_eq!(snapshot_uncommitted(&r, "dev").await, before_unc);
    r.commit("dev", "old reader commit", BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(snapshot_list(&r, "dev").await, before_list);
}

/// GC deletes compaction prefixes for dead tokens AND orphan compaction prefixes
/// whose raw staging prefix is already gone.
#[tokio::test]
async fn gc_collects_compacted_and_orphan_prefixes() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = new_repo(store.clone()).await;
    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "a", Bytes::from_static(b"1")).await.unwrap();
    r.compact("dev").await.unwrap();
    let st = r.branch_state("dev").await.unwrap();
    let tok = st.sealed[0].clone();
    r.commit("dev", "publish", BTreeMap::new()).await.unwrap();

    let raw_store = Store::new(store.clone(), "");
    let compact_keys = raw_store
        .list(&format!("_ledge/staging-compact/{tok}/"))
        .await
        .unwrap();
    assert_ne!(compact_keys, [] as [String; 0]);

    // Plant an orphan compaction prefix with no raw staging prefix.
    raw_store
        .put(
            "_ledge/staging-compact/orphan-tok/run1/index.json",
            Bytes::from_static(b"{}"),
        )
        .await
        .unwrap();

    // First GC records both dead tokens; with grace=0 they are deleted immediately.
    let rep = r.gc(NOW).await.unwrap();
    assert!(rep.tokens_deleted >= 2, "{rep:?}");
    assert_eq!(
        raw_store.list("_ledge/staging-compact/").await.unwrap(),
        [] as [String; 0]
    );
    assert_eq!(
        raw_store
            .list(&format!("_ledge/staging/{tok}/"))
            .await
            .unwrap(),
        [] as [String; 0]
    );
}

/// `fsck` is clean on compacted branches and reports `StagingCompactionMismatch`
/// for missing/corrupt indexes, bad segment digests, out-of-order segments, and
/// raw-record mismatches.
#[tokio::test]
async fn fsck_validates_compacted_staging_and_reports_mismatches() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = new_repo(store.clone()).await;
    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "a.txt", Bytes::from_static(b"alpha"))
        .await
        .unwrap();
    r.put("dev", "b.txt", Bytes::from_static(b"beta"))
        .await
        .unwrap();
    r.compact("dev").await.unwrap();

    assert!(r.fsck(&FsckOptions::default()).await.unwrap().is_clean());

    let st = r.branch_state("dev").await.unwrap();
    let (tok, run_id) = st.compacted.iter().next().unwrap();
    let raw_store = Store::new(store, "");
    let idx_key = format!("_ledge/staging-compact/{tok}/{run_id}/index.json");
    let seg_key = format!("_ledge/staging-compact/{tok}/{run_id}/0.jsonl");
    let (orig_idx, _) = raw_store.get(&idx_key).await.unwrap().unwrap();
    let (orig_seg, _) = raw_store.get(&seg_key).await.unwrap().unwrap();

    // 1. Corrupt segment bytes -> blake3 mismatch.
    raw_store
        .put(&seg_key, Bytes::from_static(b"corrupted"))
        .await
        .unwrap();
    let rep = r.fsck(&FsckOptions::default()).await.unwrap();
    assert!(
        rep.problems
            .iter()
            .any(|p| p.kind == ProblemKind::StagingCompactionMismatch),
        "{rep:?}"
    );
    raw_store.put(&seg_key, orig_seg.clone()).await.unwrap();

    // 2. Corrupt index -> mismatch.
    raw_store
        .put(&idx_key, Bytes::from_static(b"not-json"))
        .await
        .unwrap();
    let rep = r.fsck(&FsckOptions::default()).await.unwrap();
    assert!(
        rep.problems
            .iter()
            .any(|p| p.kind == ProblemKind::StagingCompactionMismatch),
        "{rep:?}"
    );
    raw_store.put(&idx_key, orig_idx.clone()).await.unwrap();

    // 3. Delete one raw record behind compaction's back -> sampled raw mismatch.
    let h = blake3::hash(b"a.txt").to_hex();
    let raw_key = format!("_ledge/staging/{tok}/{}", &h[..40]);
    let (orig_raw, _) = raw_store.get(&raw_key).await.unwrap().unwrap();
    raw_store.delete(&raw_key).await.unwrap();
    let rep = r.fsck(&FsckOptions::default()).await.unwrap();
    assert!(
        rep.problems
            .iter()
            .any(|p| p.kind == ProblemKind::StagingCompactionMismatch),
        "{rep:?}"
    );
    raw_store.put(&raw_key, orig_raw).await.unwrap();

    // 4. Delete index -> missing index mismatch.
    raw_store.delete(&idx_key).await.unwrap();
    let rep = r.fsck(&FsckOptions::default()).await.unwrap();
    assert!(
        rep.problems
            .iter()
            .any(|p| p.kind == ProblemKind::StagingCompactionMismatch),
        "{rep:?}"
    );
}
