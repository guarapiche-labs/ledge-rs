//! Property tests for the prolly tree.

use std::collections::BTreeMap;
use std::sync::Arc;

use ledge_rs_core::{Entry, Store, TreeConfig, Trees};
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
