//! `fsck` (design 0007): corrupt each kind of object and check it is reported.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{DataCheck, FsckOptions, ProblemKind, RepoOptions, Repository, TreeConfig};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

struct Fixture {
    store: Arc<dyn ObjectStore>,
    r: Repository,
}

/// main: two commits; `dev` with an uncommitted file; tag `v1`.
async fn fixture() -> Fixture {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = Repository::create(
        store.clone(),
        "",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r.put("main", "a.csv", Bytes::from_static(b"x,y\n1,2\n"))
        .await
        .unwrap();
    r.commit("main", "one", BTreeMap::new()).await.unwrap();
    r.put("main", "b.csv", Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    r.commit("main", "two", BTreeMap::new()).await.unwrap();
    r.create_tag("v1", "main").await.unwrap();
    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "wip.txt", Bytes::from_static(b"wip"))
        .await
        .unwrap();
    Fixture { store, r }
}

impl Fixture {
    async fn keys(&self, prefix: &str) -> Vec<String> {
        use futures::TryStreamExt;
        let mut keys: Vec<String> = self
            .store
            .list(Some(&Path::from(prefix)))
            .map_ok(|m| m.location.to_string())
            .try_collect()
            .await
            .unwrap();
        keys.sort();
        keys
    }
    async fn write(&self, key: &str, bytes: &[u8]) {
        self.store
            .put(&Path::from(key), PutPayload::from(bytes.to_vec()))
            .await
            .unwrap();
    }
    async fn remove(&self, key: &str) {
        self.store.delete(&Path::from(key)).await.unwrap();
    }
    async fn kinds(&self, verify: DataCheck) -> Vec<ProblemKind> {
        let rep = self
            .r
            .fsck(&FsckOptions {
                verify_data: verify,
            })
            .await
            .unwrap();
        rep.problems.iter().map(|p| p.kind).collect()
    }
    async fn address(&self, reference: &str, path: &str) -> String {
        self.r.stat(reference, path).await.unwrap().unwrap().address
    }
}

#[tokio::test]
async fn a_healthy_repository_is_clean() {
    let f = fixture().await;
    let rep =
        f.r.fsck(&FsckOptions {
            verify_data: DataCheck::All,
        })
        .await
        .unwrap();
    assert!(rep.is_clean(), "{rep:?}");
    assert_eq!(rep.refs, 3, "main, dev, v1");
    assert_eq!(rep.commits, 3, "root + two");
    assert_eq!(rep.staged_records, 1);
    assert_eq!(rep.data_objects, 3, "a, b and wip");
    assert_eq!(rep.data_verified, 3);
}

#[tokio::test]
async fn missing_and_corrupt_commits() {
    let f = fixture().await;
    let head = f.r.resolve("main").await.unwrap();
    let parent = f.r.resolve("main~1").await.unwrap();
    let key = |id: &ledge_rs_core::CommitId| {
        let h = id.to_string();
        format!("_ledge/commits/{}/{h}", &h[..2])
    };
    f.remove(&key(&parent)).await;
    assert_eq!(f.kinds(DataCheck::None).await, [ProblemKind::CommitMissing]);

    let f = fixture().await;
    let head2 = f.r.resolve("main").await.unwrap();
    let k = key(&head2);
    let mut bytes = f
        .store
        .get(&Path::from(k.as_str()))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    let at = bytes.iter().position(|b| *b == b't').unwrap(); // inside "two"
    bytes[at] = b'T';
    f.write(&k, &bytes).await;
    // main and v1 both point at it; one problem per object
    assert_eq!(f.kinds(DataCheck::None).await, [ProblemKind::CommitCorrupt]);
    let _ = head;
}

#[tokio::test]
async fn dangling_and_corrupt_refs() {
    let f = fixture().await;
    f.write(
        "_ledge/refs/tags/ghost",
        format!("{{\"commit\":\"{}\"}}", "ab".repeat(32)).as_bytes(),
    )
    .await;
    f.write("_ledge/refs/branches/broken", b"{not json").await;
    let rep = f.r.fsck(&FsckOptions::default()).await.unwrap();
    let got: Vec<_> = rep
        .problems
        .iter()
        .map(|p| (p.kind, p.key.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            (ProblemKind::RefCorrupt, "_ledge/refs/branches/broken"),
            (ProblemKind::RefDangling, "_ledge/refs/tags/ghost"),
        ]
    );
}

#[tokio::test]
async fn missing_and_corrupt_nodes() {
    let f = fixture().await;
    let nodes = f.keys("_ledge/nodes").await;
    // the tree of `main` (and v1, dev): a single leaf
    let c =
        f.r.commit_info(f.r.resolve("main").await.unwrap())
            .await
            .unwrap();
    let leaf = format!("_ledge/nodes/{}", c.tree);
    assert!(nodes.contains(&leaf));
    f.write(&leaf, b"garbage").await;
    assert_eq!(f.kinds(DataCheck::None).await, [ProblemKind::NodeCorrupt]);
    f.remove(&leaf).await;
    assert_eq!(f.kinds(DataCheck::None).await, [ProblemKind::NodeMissing]);
}

#[tokio::test]
async fn missing_resized_and_altered_data() {
    let f = fixture().await;
    let a = f.address("main", "a.csv").await;
    f.remove(&a).await;
    let rep = f.r.fsck(&FsckOptions::default()).await.unwrap();
    assert_eq!(rep.problems.len(), 1);
    assert_eq!(rep.problems[0].kind, ProblemKind::DataMissing);
    assert!(rep.problems[0].detail.contains("a.csv"), "{rep:?}");

    let f = fixture().await;
    let b = f.address("main", "b.csv").await;
    f.write(&b, b"longer than before").await;
    assert_eq!(f.kinds(DataCheck::None).await, [ProblemKind::DataSize]);

    // Same size, different bytes: only content verification sees it.
    let f = fixture().await;
    let b = f.address("main", "b.csv").await;
    f.write(&b, b"c\n").await;
    assert_eq!(f.kinds(DataCheck::None).await, []);
    assert_eq!(f.kinds(DataCheck::All).await, [ProblemKind::DataChecksum]);
    assert_eq!(
        f.kinds(DataCheck::Sample(1.0)).await,
        [ProblemKind::DataChecksum]
    );
    assert_eq!(f.kinds(DataCheck::Sample(0.0)).await, []);

    // Uncommitted data is checked too.
    let f = fixture().await;
    let wip = f.address("dev", "wip.txt").await;
    f.remove(&wip).await;
    let rep = f.r.fsck(&FsckOptions::default()).await.unwrap();
    assert_eq!(rep.problems[0].kind, ProblemKind::DataMissing);
    assert!(
        rep.problems[0].detail.contains("uncommitted wip.txt"),
        "{rep:?}"
    );
}

#[tokio::test]
async fn corrupt_and_misplaced_staged_records() {
    let f = fixture().await;
    // Records of committed (dead) tokens stay until GC; dev's live one holds wip.txt.
    let mut live = None;
    for k in f.keys("_ledge/staging").await {
        let b = f
            .store
            .get(&Path::from(k.as_str()))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        if String::from_utf8_lossy(&b).contains("wip.txt") {
            live = Some(k);
        }
    }
    let rec = &live.unwrap();
    let token_dir = &rec[..rec.rfind('/').unwrap()];
    // a valid record, under another path's key
    let body = f
        .store
        .get(&Path::from(rec.as_str()))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    f.write(&format!("{token_dir}/{}", "0".repeat(40)), &body)
        .await;
    f.write(rec, b"{\"path\":").await;
    let kinds = f.kinds(DataCheck::None).await;
    assert_eq!(
        kinds,
        [ProblemKind::StagedCorrupt, ProblemKind::StagedCorrupt]
    );
}

/// Objects read and cached before the damage are still re-read.
#[tokio::test]
async fn caches_are_bypassed() {
    let f = fixture().await;
    assert_eq!(f.r.get("main", "a.csv").await.unwrap().unwrap().len(), 8); // warms caches
    let c =
        f.r.commit_info(f.r.resolve("main").await.unwrap())
            .await
            .unwrap();
    f.write(&format!("_ledge/nodes/{}", c.tree), b"garbage")
        .await;
    assert_eq!(f.kinds(DataCheck::None).await, [ProblemKind::NodeCorrupt]);
}

/// No false alarms while writers commit, branches come and go and GC
/// collects (grace 0): every report from a concurrent fsck is clean.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_false_positives_under_concurrency() {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Latency makes the steps of fsck, GC and writers interleave.
    let store = ledge_rs_core::Store::new(Arc::new(InMemory::new()), "").with_latency(
        std::time::Duration::from_micros(200),
        std::time::Duration::from_millis(2),
    );
    let r = Repository::create_on(store, "main", TreeConfig::default(), RepoOptions::default())
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r.put("main", "seed", Bytes::from_static(b"s"))
        .await
        .unwrap();
    r.commit("main", "seed", BTreeMap::new()).await.unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let worker = {
        let (r, done) = (r.clone(), done.clone());
        tokio::spawn(async move {
            for i in 0u8..30 {
                let b = format!("tmp-{i}");
                r.create_branch(&b, "main").await.unwrap();
                r.put(&b, &format!("t/{i}"), Bytes::from(vec![i; 64]))
                    .await
                    .unwrap();
                r.commit(&b, "t", BTreeMap::new()).await.unwrap();
                if i % 3 == 0 {
                    r.merge(&b, "main", &ledge_rs_core::MergeOptions::default())
                        .await
                        .unwrap();
                }
                r.delete_branch(&b).await.unwrap();
                r.gc(ledge_rs_core::GcOptions {
                    grace: std::time::Duration::ZERO,
                    dry_run: false,
                })
                .await
                .unwrap();
            }
            done.store(true, Ordering::Relaxed);
        })
    };
    let mut runs = 0;
    while !done.load(Ordering::Relaxed) {
        let rep = r.fsck(&FsckOptions::default()).await.unwrap();
        assert!(rep.is_clean(), "run {runs}: {rep:?}");
        runs += 1;
    }
    worker.await.unwrap();
    assert!(runs > 3, "fsck ran {runs} times");
}
