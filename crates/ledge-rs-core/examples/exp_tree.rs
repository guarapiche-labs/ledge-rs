//! Experiments E1/E2: structural sharing and diff cost of the prolly tree.
//!
//!     cargo run --release -p ledge-rs-core --example exp_tree
//!
//! A 1M-entry repository-like keyspace (Hive-style partitions of Parquet
//! files). For each change size we apply a batch and measure what one
//! commit writes, and what a diff between the two versions reads (cold cache).
//! Baseline: fixed-size chunking (a cut every `leaf_target` entries by
//! position), computed in memory, to show why content-defined boundaries matter.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    clippy::unreadable_literal,
    clippy::items_after_statements,
    clippy::doc_markdown,
    clippy::cast_sign_loss,
    clippy::many_single_char_names
)]

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use ledge_rs_core::{Entry, Store, TreeConfig, Trees};
use object_store::memory::InMemory;
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{Rng, SeedableRng};

const N: usize = 1_000_000;

fn entry(rng: &mut StdRng) -> Entry {
    let v: u64 = rng.random();
    Entry {
        address: format!(
            "data/{:02x}/{}",
            v & 0xff,
            ulid::Ulid::from_parts(v, u128::from(v))
                .to_string()
                .to_lowercase()
        ),
        size: v % 200_000_000,
        checksum: format!("{:064x}", u128::from(v) * 0x9e37_79b9_7f4a_7c15),
        content_type: None,
        mtime_ms: 1_765_000_000_000,
        metadata: BTreeMap::new(),
    }
}

fn key(table: usize, day: usize, part: usize) -> String {
    format!(
        "warehouse/table_{table:02}/date=2026-{:02}-{:02}/part-{part:05}.parquet",
        day / 28 + 1,
        day % 28 + 1
    )
}

/// Fixed-size chunking baseline: hashes of leaves cut every `target` entries.
fn fixed_leaves(sorted: &[(String, Entry)], target: usize) -> Vec<blake3::Hash> {
    sorted
        .chunks(target)
        .map(|c| {
            let mut h = blake3::Hasher::new();
            for (k, e) in c {
                h.update(k.as_bytes());
                h.update(&e.identity());
            }
            h.finalize()
        })
        .collect()
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let mut rng = StdRng::seed_from_u64(42);
    // 40 tables x 250 days x 100 parts = 1M files
    let mut model: BTreeMap<String, Entry> = BTreeMap::new();
    for t in 0..40 {
        for d in 0..250 {
            for p in 0..100 {
                model.insert(key(t, d, p), entry(&mut rng));
            }
        }
    }
    assert_eq!(model.len(), N);

    for cfg in [
        TreeConfig {
            leaf_target: 128,
            inner_target: 128,
        },
        TreeConfig {
            leaf_target: 512,
            inner_target: 128,
        },
        TreeConfig {
            leaf_target: 2048,
            inner_target: 128,
        },
    ] {
        let store = Store::new(Arc::new(InMemory::new()), "");
        let trees = Trees::new(store.clone(), cfg);
        let t0 = Instant::now();
        let root = trees
            .build(model.clone().into_iter().collect())
            .await
            .unwrap();
        let built = store.stats();
        let total_nodes = trees.node_ids(root).await.unwrap().len();
        println!(
            "\n### leaf_target={}, inner_target={}: {N} entries -> {total_nodes} nodes, {:.1} MiB metadata, built in {:.1}s ({:.0} B/entry)\n",
            cfg.leaf_target,
            cfg.inner_target,
            built.bytes_written as f64 / 1048576.0,
            t0.elapsed().as_secs_f64(),
            built.bytes_written as f64 / N as f64,
        );
        println!(
            "| change | k | nodes written | KiB written | commit ms | diff GETs (cold) | diff KiB read | diff ms | fixed-size baseline: leaves rewritten |"
        );
        println!("|---|---|---|---|---|---|---|---|---|");
        let keys: Vec<String> = model.keys().cloned().collect();
        let old_sorted: Vec<(String, Entry)> = model.clone().into_iter().collect();
        let old_fixed = fixed_leaves(&old_sorted, cfg.leaf_target as usize);
        for (kind, k) in [
            ("update random", 1),
            ("update random", 100),
            ("update random", 10_000),
            ("insert random", 1),
            ("insert random", 100),
            ("append new partition", 100),
            ("append new partition", 10_000),
            ("delete random", 100),
        ] {
            let mut changes: BTreeMap<String, Option<Entry>> = BTreeMap::new();
            match kind {
                "update random" => {
                    for key in keys.choose_multiple(&mut rng, k) {
                        changes.insert(key.clone(), Some(entry(&mut rng)));
                    }
                }
                "insert random" => {
                    while changes.len() < k {
                        let base = keys.choose(&mut rng).unwrap();
                        changes.insert(
                            format!("{base}.extra-{}", rng.random::<u32>()),
                            Some(entry(&mut rng)),
                        );
                    }
                }
                "append new partition" => {
                    let t = rng.random_range(0..40);
                    for p in 0..k {
                        changes.insert(key(t, 250 + p / 100, p % 100), Some(entry(&mut rng)));
                    }
                }
                _ => {
                    for key in keys.choose_multiple(&mut rng, k) {
                        changes.insert(key.clone(), None);
                    }
                }
            }
            // ledge: incremental apply
            let before = store.stats();
            let t1 = Instant::now();
            let new_root = trees.apply(root, changes.clone()).await.unwrap();
            let commit_ms = t1.elapsed().as_secs_f64() * 1e3;
            let w = store.stats() - before;
            // diff, cold cache
            trees.clear_cache();
            let before = store.stats();
            let t2 = Instant::now();
            let d = trees.diff(root, new_root).await.unwrap();
            let diff_ms = t2.elapsed().as_secs_f64() * 1e3;
            let r = store.stats() - before;
            assert_eq!(d.len(), changes.len(), "diff size");
            // baseline: fixed-size leaves
            let mut m2 = model.clone();
            for (key, v) in &changes {
                match v {
                    Some(e) => m2.insert(key.clone(), e.clone()),
                    None => m2.remove(key),
                };
            }
            let new_sorted: Vec<(String, Entry)> = m2.into_iter().collect();
            let old_set: HashSet<_> = old_fixed.iter().collect();
            let rewritten = fixed_leaves(&new_sorted, cfg.leaf_target as usize)
                .iter()
                .filter(|h| !old_set.contains(h))
                .count();
            println!(
                "| {kind} | {k} | {} | {:.0} | {commit_ms:.0} | {} | {:.0} | {diff_ms:.0} | {rewritten} |",
                w.puts,
                w.bytes_written as f64 / 1024.0,
                r.gets,
                r.bytes_read as f64 / 1024.0,
            );
        }
        // History independence: same contents via 20 batches in random order == one build.
        let mut shuffled: Vec<(String, Entry)> = model
            .iter()
            .take(50_000)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let direct = trees.build(shuffled.clone()).await.unwrap();
        use rand::seq::SliceRandom;
        shuffled.shuffle(&mut rng);
        let mut incremental = trees.empty().await.unwrap();
        for batch in shuffled.chunks(2500) {
            incremental = trees
                .apply(
                    incremental,
                    batch
                        .iter()
                        .map(|(k, v)| (k.clone(), Some(v.clone())))
                        .collect(),
                )
                .await
                .unwrap();
        }
        println!(
            "\nHistory independence (50k entries, 20 shuffled batches vs one build): {}",
            if direct == incremental {
                "same root ✅"
            } else {
                "DIFFERENT ❌"
            }
        );
    }
}
