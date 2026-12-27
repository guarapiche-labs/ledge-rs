//! Property tests for the prolly tree.

use std::collections::BTreeMap;
use std::sync::Arc;

use ledge_rs_core::{Cache, Entry, Store, TreeConfig, TreeId, Trees};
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

fn trees(cfg: TreeConfig) -> Trees {
    Trees::new(Store::new(Arc::new(InMemory::new()), ""), cfg)
}

/// Small targets so modest key counts produce multi-level trees.
const SMALL: TreeConfig = TreeConfig {
    leaf_target: 8,
    inner_target: 4,
};

fn key(rng: &mut StdRng, space: u32) -> String {
    format!(
        "dir{}/file-{:05}.parquet",
        rng.random_range(0..10),
        rng.random_range(0..space)
    )
}

/// apply(build(A), changes) must equal build(A + changes): the incremental
/// path and a full rebuild produce the same root, so trees are history-independent.
#[tokio::test]
async fn incremental_apply_equals_full_rebuild() {
    let t = trees(SMALL);
    for seed in 0..200u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut model: BTreeMap<String, Entry> = BTreeMap::new();
        let n = rng.random_range(0..400);
        for _ in 0..n {
            model.insert(key(&mut rng, 2000), entry(rng.random()));
        }
        let mut root = t.build(model.clone().into_iter().collect()).await.unwrap();

        for _round in 0..4 {
            let mut changes = BTreeMap::new();
            for _ in 0..rng.random_range(0..60) {
                let k = if rng.random_bool(0.5) && !model.is_empty() {
                    // existing key (update or delete)
                    let i = rng.random_range(0..model.len());
                    model.keys().nth(i).unwrap().clone()
                } else {
                    key(&mut rng, 2000)
                };
                let v = if rng.random_bool(0.3) {
                    None
                } else {
                    Some(entry(rng.random()))
                };
                changes.insert(k, v);
            }
            for (k, v) in &changes {
                match v {
                    Some(e) => model.insert(k.clone(), e.clone()),
                    None => model.remove(k),
                };
            }
            root = t.apply(root, changes).await.unwrap();
            let rebuilt = t.build(model.clone().into_iter().collect()).await.unwrap();
            assert_eq!(root, rebuilt, "seed {seed}: incremental != rebuild");
            let all = t.scan(root, "").await.unwrap();
            assert_eq!(
                all,
                model.clone().into_iter().collect::<Vec<_>>(),
                "seed {seed}: contents"
            );
        }
    }
}

#[tokio::test]
async fn get_scan_and_diff_match_a_model() {
    let t = trees(SMALL);
    let mut rng = StdRng::seed_from_u64(7);
    let mut a: BTreeMap<String, Entry> = BTreeMap::new();
    for _ in 0..1500 {
        a.insert(key(&mut rng, 5000), entry(rng.random()));
    }
    let mut b = a.clone();
    for _ in 0..100 {
        let k = key(&mut rng, 5000);
        if rng.random_bool(0.3) {
            b.remove(&k);
        } else {
            b.insert(k, entry(rng.random()));
        }
    }
    let ra = t.build(a.clone().into_iter().collect()).await.unwrap();
    let rb = t.build(b.clone().into_iter().collect()).await.unwrap();

    for (k, v) in a.iter().take(200) {
        assert_eq!(t.get(ra, k).await.unwrap().as_ref(), Some(v));
    }
    assert_eq!(t.get(ra, "zzz-missing").await.unwrap(), None);
    let scanned = t.scan(ra, "dir3/").await.unwrap();
    let expected: Vec<_> = a
        .iter()
        .filter(|(k, _)| k.starts_with("dir3/"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(scanned, expected);

    let diff = t.diff(ra, rb).await.unwrap();
    let mut expected = Vec::new();
    for k in a
        .keys()
        .chain(b.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if a.get(k) != b.get(k) {
            expected.push((k.clone(), a.get(k).cloned(), b.get(k).cloned()));
        }
    }
    let got: Vec<_> = diff
        .into_iter()
        .map(|c| (c.path, c.left, c.right))
        .collect();
    assert_eq!(got, expected);
    assert_eq!(t.diff(ra, ra).await.unwrap(), vec![]);
}

#[tokio::test]
async fn no_op_writes_keep_the_tree() {
    let t = trees(SMALL);
    let base: Vec<_> = (0..100).map(|i| (format!("k{i:03}"), entry(i))).collect();
    let root = t.build(base.clone()).await.unwrap();
    // Same content at a different physical address and mtime: same identity.
    let mut same = entry(5);
    same.address = "data/elsewhere".into();
    same.mtime_ms = 99;
    let changes = BTreeMap::from([("k005".to_string(), Some(same)), ("nope".to_string(), None)]);
    assert_eq!(t.apply(root, changes).await.unwrap(), root);
}

#[tokio::test]
async fn empty_trees() {
    let t = trees(SMALL);
    let empty = t.empty().await.unwrap();
    assert_eq!(t.build(vec![]).await.unwrap(), empty);
    let one = t
        .apply(empty, BTreeMap::from([("a".to_string(), Some(entry(1)))]))
        .await
        .unwrap();
    assert_ne!(one, empty);
    let back = t
        .apply(one, BTreeMap::from([("a".to_string(), None)]))
        .await
        .unwrap();
    assert_eq!(back, empty);
}

/// A random tree, and one with some of its keys changed, added and removed.
async fn two_trees(t: &Trees, rng: &mut StdRng) -> [(BTreeMap<String, Entry>, TreeId); 2] {
    let files = rng.random_range(0..500);
    let a: BTreeMap<String, Entry> = (0..files)
        .map(|_| (key(rng, 1000), entry(rng.random())))
        .collect();
    let mut b = a.clone();
    let edits = [0, 1, 5, 200][rng.random_range(0..4)];
    for _ in 0..edits {
        let k = key(rng, 1000);
        if rng.random_bool(0.4) {
            // A run of keys, so whole leaves go.
            let gone: Vec<String> = b.range(k..).take(5).map(|(k, _)| k.clone()).collect();
            b.retain(|k, _| !gone.contains(k));
        } else {
            b.insert(k, entry(rng.random()));
        }
    }
    let ra = t.build(a.clone().into_iter().collect()).await.unwrap();
    let rb = t.build(b.clone().into_iter().collect()).await.unwrap();
    [(a, ra), (b, rb)]
}

/// Pages put together are the whole listing and the whole diff, whatever
/// their size and wherever they start.
#[tokio::test]
async fn pages_put_together_are_the_whole() {
    let t = trees(SMALL);
    let (mut listed, mut changed) = (0, 0);
    for seed in 0..150u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let [(model, a), (_, b)] = two_trees(&t, &mut rng).await;
        let limit = [1, 2, 7, 64, 1000][rng.random_range(0..5)];
        // Also starting from a key that isn't there, and past the end.
        let start = [None, Some("dir4/"), Some("dir7/file-00500x"), Some("e")]
            [rng.random_range(0..4)]
        .map(str::to_owned);
        let at = format!("seed {seed}, limit {limit}, after {start:?}");
        let rest = |k: &String| start.as_ref().is_none_or(|s| k > s);

        for prefix in ["", "dir3/", "dir3/file-00", "nope", "zzz"] {
            let want: Vec<String> = model
                .keys()
                .filter(|k| k.starts_with(prefix) && rest(k))
                .cloned()
                .collect();
            let (mut got, mut after) = (Vec::new(), start.clone());
            loop {
                let (page, more) = t
                    .scan_page(a, prefix, after.as_deref(), limit)
                    .await
                    .unwrap();
                assert!(
                    page.len() <= limit && (!more || page.len() == limit),
                    "{at}"
                );
                got.extend(page.into_iter().map(|(k, _)| k));
                if !more {
                    break;
                }
                after = got.last().cloned();
            }
            assert_eq!(got, want, "{at}, prefix {prefix}");
            listed += got.len();
        }

        for (l, r) in [(a, b), (b, a), (a, a)] {
            let mut want = t.diff(l, r).await.unwrap();
            want.retain(|c| rest(&c.path));
            let (mut got, mut after) = (Vec::new(), start.clone());
            loop {
                let (page, more) = t.diff_page(l, r, after.as_deref(), limit).await.unwrap();
                assert!(
                    page.len() <= limit && (!more || page.len() == limit),
                    "{at}"
                );
                after = page.last().map(|c| c.path.clone()).or(after);
                got.extend(page);
                if !more {
                    break;
                }
            }
            assert_eq!(got, want, "{at}");
            changed += got.len();
        }
    }
    assert!(listed > 10_000 && changed > 1000, "{listed} {changed}");
}

/// A page reads its own leaves, not the tree: 20,000 files, a few reads.
#[tokio::test]
async fn a_page_reads_only_what_it_returns() {
    let store = Store::new(Arc::new(InMemory::new()), "");
    let t = Trees::with_cache(store.clone(), TreeConfig::default(), Cache::new(0));
    let files = |v: u64| -> Vec<(String, Entry)> {
        (0..20_000)
            .map(|i| (format!("f{i:06}"), entry(i + v)))
            .collect()
    };
    let (a, b) = (
        t.build(files(0)).await.unwrap(),
        t.build(files(1)).await.unwrap(),
    );
    let start = store.stats();
    let mut last = 0;
    // Reads since the last call.
    let mut reads = || {
        let total = (store.stats() - start).gets;
        total - std::mem::replace(&mut last, total)
    };
    t.scan(a, "").await.unwrap();
    let whole = reads();
    for after in [None, Some("f010000"), Some("f019990")] {
        let (page, _) = t.scan_page(a, "", after, 10).await.unwrap();
        let n = reads();
        assert!(
            !page.is_empty() && n <= 6 && n * 5 < whole,
            "{n} of {whole}"
        );
    }
    let (page, more) = t.diff_page(a, b, Some("f010000"), 10).await.unwrap();
    let n = reads();
    assert_eq!((page.len(), more), (10, true));
    assert!(
        n * 3 < whole * 2,
        "{n} for a page, {whole} for one whole tree"
    );
}
