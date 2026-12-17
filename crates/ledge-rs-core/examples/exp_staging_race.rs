//! Experiment E3: does write validation prevent lost writes when commits race writers?
//!
//!     SEEDS=5 cargo run --release -p ledge-rs-core --example exp_staging_race
//!
//! 16 writers x 40 puts each, 1 or 3 committers looping `commit` concurrently,
//! over an in-memory store with 50us..3ms random latency per request.
//! Afterwards, every acknowledged path must be on main (committed or staged).

#![allow(clippy::doc_markdown)]

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ledge_rs_core::{Error, RepoOptions, Repository, Store, TreeConfig};
use object_store::memory::InMemory;

struct Outcome {
    acked: usize,
    lost: usize,
    commits: u64,
    log_len: usize,
    conflicts: u64,
    puts_per_write: f64,
    secs: f64,
}

async fn run(skip_validation: bool, committers: usize, seed: u64) -> Outcome {
    let store = Store::new(Arc::new(InMemory::new()), format!("race-{seed}"))
        .with_latency(Duration::from_micros(50), Duration::from_millis(3));
    let opts = RepoOptions {
        unsafe_skip_write_validation: skip_validation,
        ..RepoOptions::default()
    };
    let r = Repository::create_on(store, "main", TreeConfig::default(), opts)
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap(); // the race writes to main
    let (writers, per_writer) = (16, 40);
    let done = Arc::new(AtomicBool::new(false));
    let (commits, conflicts) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let start = Instant::now();
    let before = r.store().stats();

    let committer_handles: Vec<_> = (0..committers)
        .map(|_| {
            let (r, done, commits, conflicts) =
                (r.clone(), done.clone(), commits.clone(), conflicts.clone());
            tokio::spawn(async move {
                while !done.load(Ordering::Relaxed) {
                    match r.commit("main", "periodic", BTreeMap::new()).await {
                        Ok(_) => {
                            commits.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(Error::ConcurrentUpdate(_)) => {
                            conflicts.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(Error::NoChanges(_)) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
            })
        })
        .collect();
    let handles: Vec<_> = (0..writers)
        .map(|w| {
            let r = r.clone();
            tokio::spawn(async move {
                let mut acked = Vec::new();
                for i in 0..per_writer {
                    let path = format!("w{w:02}/f{i:03}");
                    r.put("main", &path, Bytes::from(path.clone()))
                        .await
                        .unwrap();
                    acked.push(path);
                }
                acked
            })
        })
        .collect();
    let mut acked = Vec::new();
    for h in handles {
        acked.extend(h.await.unwrap());
    }
    let write_stats = r.store().stats() - before;
    done.store(true, Ordering::Relaxed);
    for c in committer_handles {
        c.await.unwrap();
    }
    let _ = r.commit("main", "final", BTreeMap::new()).await;
    let present: HashSet<String> = r
        .list("main", "")
        .await
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    let log_len = r.log("main", 100_000).await.unwrap().len();
    Outcome {
        log_len,
        acked: acked.len(),
        lost: acked.iter().filter(|p| !present.contains(*p)).count(),
        commits: commits.load(Ordering::Relaxed),
        conflicts: conflicts.load(Ordering::Relaxed),
        #[allow(clippy::cast_precision_loss)]
        puts_per_write: write_stats.puts as f64 / acked.len() as f64,
        secs: start.elapsed().as_secs_f64(),
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    println!(
        "| protocol | committers | seed | acked writes | lost | successful commit() calls | commits on main (incl. initial + final) | commit() errors (ConcurrentUpdate) | PUTs/write (incl. committer) | secs |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for (name, skip, committers) in [
        ("validated (design)", false, 1),
        ("validated (design)", false, 3),
        ("naive (no re-read)", true, 1),
    ] {
        let mut total_lost = 0;
        let seeds: u64 = std::env::var("SEEDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5);
        for seed in 0..seeds {
            let o = run(skip, committers, seed).await;
            total_lost += o.lost;
            println!(
                "| {name} | {committers} | {seed} | {} | {} | {} | {} | {} | {:.2} | {:.1} |",
                o.acked, o.lost, o.commits, o.log_len, o.conflicts, o.puts_per_write, o.secs
            );
        }
        eprintln!("{name} x{committers}: total lost = {total_lost}");
    }
}
