//! Deferred node writes (design 0019): a `TreeBatch` builds a chain of trees
//! in memory and stores all their new nodes in one concurrent flush.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ledge_rs_core::{Entry, Error, Store, TreeConfig, Trees};
use object_store::memory::InMemory;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

fn entry(v: u64) -> Entry {
    Entry {
        address: format!("data/{v}"),
        size: v,
        checksum: format!("{v:064x}"),
        content_type: None,
        mtime_ms: 0,
        metadata: BTreeMap::new(),
    }
}

/// Small targets so modest key counts produce multi-level trees.
const SMALL: TreeConfig = TreeConfig {
    leaf_target: 8,
    inner_target: 4,
};

fn store() -> Store {
    Store::new(Arc::new(InMemory::new()), "")
}

fn changes(rng: &mut StdRng, n: usize, space: u32) -> BTreeMap<String, Option<Entry>> {
    (0..n)
        .map(|_| {
            let k = format!(
                "dir{}/f-{:05}",
                rng.random_range(0..10),
                rng.random_range(0..space)
            );
            let v = rng.random_range(0..4u64);
            (k, (v != 0).then(|| entry(rng.random_range(1..1_000_000))))
        })
        .collect()
}

/// A chain of applies in a batch gives the same roots as applying one by
/// one with immediate writes, and after the flush every tree reads the
/// same from storage with a cold cache.
#[tokio::test]
async fn a_batched_chain_equals_applying_one_by_one() {
    for seed in 0..8u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let base: Vec<(String, Entry)> = (0..2000u64)
            .map(|i| (format!("dir{}/f-{:05}", i % 10, i), entry(i + 1)))
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .collect();
        let steps: Vec<_> = (0..12).map(|_| changes(&mut rng, 30, 3000)).collect();

        let direct = Trees::new(store(), SMALL);
        let mut root = direct.build(base.clone()).await.unwrap();
        let mut want = Vec::new();
        for c in &steps {
            root = direct.apply(root, c.clone()).await.unwrap();
            want.push(root);
        }

        let st = store();
        let trees = Trees::new(st.clone(), SMALL);
        let start = trees.build(base).await.unwrap();
        let puts_before = st.stats().puts;
        let batch = trees.batch();
        let mut root = start;
        let mut got = Vec::new();
        for c in &steps {
            root = batch.apply(root, c.clone()).await.unwrap();
            got.push(root);
        }
        assert_eq!(got, want, "seed {seed}: same roots");
        assert_eq!(
            st.stats().puts,
            puts_before,
            "seed {seed}: nothing stored before the flush"
        );
        // Trees built in the batch read back from the batch.
        for (path, e) in steps.last().unwrap() {
            assert_eq!(
                &batch.get(root, path).await.unwrap(),
                e,
                "seed {seed}: {path}"
            );
        }
        let pending = batch.pending();
        assert!(pending > 0);
        let stored = batch.flush().await.unwrap();
        assert_eq!(stored, pending);
        assert_eq!(
            st.stats().puts - puts_before,
            pending as u64,
            "one put per new node"
        );

        // From storage, with nothing cached, every tree of the chain is whole.
        trees.clear_cache();
        for (r, w) in got.iter().zip(&want) {
            assert_eq!(
                trees.scan(*r, "").await.unwrap(),
                direct.scan(*w, "").await.unwrap(),
                "seed {seed}"
            );
        }
    }
}

#[tokio::test]
async fn nothing_is_readable_from_storage_before_the_flush() {
    let trees = Trees::new(store(), SMALL);
    let empty = trees.empty().await.unwrap();
    let batch = trees.batch();
    let root = batch
        .apply(empty, BTreeMap::from([("a".to_owned(), Some(entry(1)))]))
        .await
        .unwrap();
    assert!(matches!(
        trees.get(root, "a").await,
        Err(Error::NotFound(_))
    ));
    batch.flush().await.unwrap();
    assert_eq!(trees.get(root, "a").await.unwrap(), Some(entry(1)));
}

#[tokio::test]
async fn unchanged_and_stored_nodes_are_not_written_again() {
    let st = store();
    let trees = Trees::new(st.clone(), SMALL);
    let entries: Vec<_> = (0..500u64)
        .map(|i| (format!("k{i:04}"), entry(i + 1)))
        .collect();
    let root = trees.build(entries).await.unwrap();
    let batch = trees.batch();
    // Writing identical entries is no change.
    let same = batch
        .apply(root, BTreeMap::from([("k0007".to_owned(), Some(entry(8)))]))
        .await
        .unwrap();
    assert_eq!(same, root);
    assert_eq!(batch.pending(), 0);
    // Applying and undoing a change returns to the stored tree.
    let changed = batch
        .apply(
            root,
            BTreeMap::from([("k0007".to_owned(), Some(entry(99)))]),
        )
        .await
        .unwrap();
    let back = batch
        .apply(
            changed,
            BTreeMap::from([("k0007".to_owned(), Some(entry(8)))]),
        )
        .await
        .unwrap();
    assert_eq!(back, root);
    let diff = batch.diff(root, changed).await.unwrap();
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].path, "k0007");
    assert_eq!(diff[0].right, Some(entry(99)));
}

/// `Trees::apply` stores what it rewrites in one concurrent round, however
/// deep the tree (#328): the changed leaf and every inner node above it
/// together, not one round trip per level.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_stores_its_nodes_in_one_round() {
    let latency = Duration::from_millis(50);
    let entries: Vec<_> = (0..5000u64)
        .map(|i| (format!("k{i:05}"), entry(i + 1)))
        .collect();
    let mem: Arc<InMemory> = Arc::new(InMemory::new());
    let root = Trees::new(Store::new(mem.clone(), ""), SMALL)
        .build(entries)
        .await
        .unwrap();
    let slow = Store::new(mem, "").with_latency(latency, latency);
    let trees = Trees::new(slow.clone(), SMALL);
    trees.scan(root, "").await.unwrap(); // warm the cache: measure writes only
    let depth = {
        let mut n = trees.load(root).await.unwrap();
        let mut depth = 1;
        while let ledge_rs_core::tree::Node::Inner { children, .. } = &*n {
            n = trees.load(children[0].id).await.unwrap();
            depth += 1;
        }
        depth
    };
    assert!(depth >= 5, "a deep tree: {depth} levels");

    let puts = slow.stats().puts;
    let t = Instant::now();
    let changed = trees
        .apply(
            root,
            BTreeMap::from([("k02500".to_owned(), Some(entry(9_999_999)))]),
        )
        .await
        .unwrap();
    let took = t.elapsed();
    assert_ne!(changed, root);
    let written = slow.stats().puts - puts;
    assert_eq!(written, depth, "one node per level");
    // One round of writes, where one per level would take `depth` rounds.
    assert!(
        took < latency * 2,
        "{written} nodes in {took:?}: more than one round of {latency:?}"
    );
    // And they are stored: a cold handle reads the new tree.
    let cold = Trees::new(slow, SMALL);
    assert_eq!(
        cold.get(changed, "k02500").await.unwrap(),
        Some(entry(9_999_999))
    );
}

/// The point of the batch: a flush is one concurrent round, however many
/// trees were chained, where applying one by one pays a round per change
/// set (and before #328, one per tree level as well).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flush_costs_one_round_of_writes() {
    let latency = Duration::from_millis(20);
    let entries: Vec<_> = (0..5000u64)
        .map(|i| (format!("k{i:05}"), entry(i + 1)))
        .collect();
    let mut rng = StdRng::seed_from_u64(7);
    let steps: Vec<BTreeMap<String, Option<Entry>>> = (0..30)
        .map(|_| {
            (0..2)
                .map(|_| {
                    (
                        format!("k{:05}", rng.random_range(0..5000)),
                        Some(entry(rng.random_range(1..1_000_000))),
                    )
                })
                .collect()
        })
        .collect();

    // The base tree is built without latency, then read and changed with it.
    let slow = |entries: Vec<(String, Entry)>| async move {
        let mem: Arc<InMemory> = Arc::new(InMemory::new());
        let root = Trees::new(Store::new(mem.clone(), ""), SMALL)
            .build(entries)
            .await
            .unwrap();
        let trees = Trees::new(Store::new(mem, "").with_latency(latency, latency), SMALL);
        // Warm the cache, so only writes are measured.
        trees.scan(root, "").await.unwrap();
        (trees, root)
    };

    let (direct, mut root) = slow(entries.clone()).await;
    let t = Instant::now();
    for c in &steps {
        root = direct.apply(root, c.clone()).await.unwrap();
    }
    let one_by_one = t.elapsed();

    let (trees, mut root) = slow(entries).await;
    let t = Instant::now();
    let batch = trees.batch();
    for c in &steps {
        root = batch.apply(root, c.clone()).await.unwrap();
    }
    let stored = batch.flush().await.unwrap();
    let batched = t.elapsed();

    assert!(
        stored > 64,
        "{stored} nodes: enough for more than one round"
    );
    eprintln!("{stored} nodes: batched {batched:?}, one by one {one_by_one:?}");
    // One by one pays at least one round per change set; the batch about one
    // round per 64 nodes (plus CPU, which dominates in debug builds).
    assert!(one_by_one >= latency * u32::try_from(steps.len()).unwrap());
    assert!(
        batched * 3 < one_by_one * 2,
        "batched {batched:?} vs one by one {one_by_one:?}"
    );
}
