//! Experiments E4-E6 against a real S3 API (RustFS, local disk).
//!
//!     S3_ENDPOINT=http://127.0.0.1:19000 S3_BUCKET=ledge-exp \
//!     AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... \
//!     cargo run --release -p ledge-rs-core --features s3 --example exp_s3
//!
//! E4: latency and request cost of each operation.
//! E5: many run branches merging into main at the same time.
//! E6: the staging race (writers vs committers) over real HTTP.
//! E7: committing N files: staged `put`+`commit` vs `upload`+`commit_changes`.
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
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bytes::Bytes;
use futures::StreamExt;
use ledge_rs_core::{Error, MergeOptions, RepoOptions, Repository, Stats, Store, TreeConfig};
use object_store::ObjectStore;
use object_store::aws::AmazonS3Builder;

fn env(k: &str, default: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| default.to_owned())
}

fn s3() -> Arc<dyn ObjectStore> {
    Arc::new(
        AmazonS3Builder::new()
            .with_endpoint(env("S3_ENDPOINT", "http://127.0.0.1:19000"))
            .with_allow_http(true)
            .with_bucket_name(env("S3_BUCKET", "ledge-exp"))
            .with_region(env("AWS_REGION", "us-east-1"))
            .with_access_key_id(env("AWS_ACCESS_KEY_ID", "admin"))
            .with_secret_access_key(env("AWS_SECRET_ACCESS_KEY", "adminadmin"))
            .build()
            .expect("s3 client"),
    )
}

async fn new_repo(name: &str) -> Repository {
    let root = format!(
        "exp/{name}-{}",
        ulid::Ulid::generate().to_string().to_lowercase()
    );
    let r = Repository::create_on(
        Store::new(s3(), root),
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap(); // experiments write to main
    r
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

/// Run `op` `n` times; print p50/p95 latency and mean requests per call.
async fn measure<F, Fut>(r: &Repository, name: &str, n: usize, mut op: F)
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = ()>,
{
    let mut ms = Vec::with_capacity(n);
    let before = r.store().stats();
    for i in 0..n {
        let t = Instant::now();
        op(i).await;
        ms.push(t.elapsed().as_secs_f64() * 1e3);
    }
    let s: Stats = r.store().stats() - before;
    println!(
        "| {name} | {n} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} |",
        pct(&mut ms, 0.5),
        pct(&mut ms, 0.95),
        s.gets as f64 / n as f64,
        s.puts as f64 / n as f64,
        s.lists as f64 / n as f64,
    );
}

async fn e4_costs() {
    println!("\n## E4: per-operation latency and requests (RustFS, local, sequential)\n");
    println!("| operation | n | p50 ms | p95 ms | GET/op | PUT/op | LIST/op |");
    println!("|---|---|---|---|---|---|---|");
    let r = new_repo("e4").await;
    let payload = Bytes::from(vec![7u8; 1024]);
    measure(&r, "put 1 KiB (data + staging + 2 ref reads)", 100, |i| {
        let (r, p) = (r.clone(), payload.clone());
        async move {
            r.put("main", &format!("seed/f{i:04}"), p).await.unwrap();
        }
    })
    .await;
    measure(&r, "stat, path staged", 50, |i| {
        let r = r.clone();
        async move {
            r.stat("main", &format!("seed/f{i:04}"))
                .await
                .unwrap()
                .unwrap();
        }
    })
    .await;
    measure(&r, "commit 100 staged", 1, |_| {
        let r = r.clone();
        async move {
            r.commit("main", "seed", BTreeMap::new()).await.unwrap();
        }
    })
    .await;
    measure(&r, "stat, path committed (warm node cache)", 50, |i| {
        let r = r.clone();
        async move {
            r.stat("main", &format!("seed/f{i:04}"))
                .await
                .unwrap()
                .unwrap();
        }
    })
    .await;
    measure(&r, "get 1 KiB, committed", 50, |i| {
        let r = r.clone();
        async move {
            r.get("main", &format!("seed/f{i:04}"))
                .await
                .unwrap()
                .unwrap();
        }
    })
    .await;
    measure(&r, "create branch", 20, |i| {
        let r = r.clone();
        async move {
            r.create_branch(&format!("b{i}"), "main").await.unwrap();
        }
    })
    .await;
    for n in [10usize, 100, 1000, 5000] {
        let r = new_repo("e4c").await;
        futures::future::join_all((0..n).map(|i| {
            let r = r.clone();
            async move {
                r.put("main", &format!("t/p{i:05}"), Bytes::from_static(b"x"))
                    .await
                    .unwrap()
            }
        }))
        .await;
        measure(&r, &format!("commit {n} staged"), 1, |_| {
            let r = r.clone();
            async move {
                r.commit("main", "c", BTreeMap::new()).await.unwrap();
            }
        })
        .await;
        measure(&r, &format!("list {n} committed"), 3, |_| {
            let r = r.clone();
            async move {
                assert_eq!(r.list("main", "t/").await.unwrap().len(), n);
            }
        })
        .await;
    }
    let r = new_repo("e4m").await;
    r.create_branch("run", "main").await.unwrap();
    for i in 0..100 {
        r.put("run", &format!("out/f{i:03}"), Bytes::from_static(b"x"))
            .await
            .unwrap();
    }
    r.commit("run", "outputs", BTreeMap::new()).await.unwrap();
    measure(&r, "merge run branch (100 files) into main", 1, |_| {
        let r = r.clone();
        async move {
            r.merge("run", "main", &MergeOptions::default())
                .await
                .unwrap();
        }
    })
    .await;
}

async fn e5_concurrent_merges(runs: usize) {
    let r = new_repo("e5").await;
    // main starts with 5k committed files
    futures::future::join_all((0..5000).map(|i| {
        let r = r.clone();
        async move {
            r.put("main", &format!("base/f{i:05}"), Bytes::from_static(b"x"))
                .await
                .unwrap()
        }
    }))
    .await;
    r.commit("main", "base", BTreeMap::new()).await.unwrap();
    for b in 0..runs {
        let name = format!("run-{b:02}");
        r.create_branch(&name, "main").await.unwrap();
        futures::future::join_all((0..50).map(|i| {
            let (r, name) = (r.clone(), name.clone());
            async move {
                r.put(
                    &name,
                    &format!("{name}/out{i:02}"),
                    Bytes::from_static(b"y"),
                )
                .await
                .unwrap()
            }
        }))
        .await;
        r.commit(&name, "outputs", BTreeMap::new()).await.unwrap();
    }
    let before = r.store().stats();
    let t = Instant::now();
    let results = futures::future::join_all((0..runs).map(|b| {
        let r = r.clone();
        async move {
            let t = Instant::now();
            let res = r
                .merge(&format!("run-{b:02}"), "main", &MergeOptions::default())
                .await;
            (res, t.elapsed().as_secs_f64() * 1e3)
        }
    }))
    .await;
    let total = t.elapsed().as_secs_f64();
    let s = r.store().stats() - before;
    let ok = results.iter().filter(|(x, _)| x.is_ok()).count();
    let mut lat: Vec<f64> = results.iter().map(|(_, ms)| *ms).collect();
    let errors: Vec<String> = results
        .iter()
        .filter_map(|(x, _)| x.as_ref().err().map(ToString::to_string))
        .collect();
    let files = r.list("main", "run-").await.unwrap().len();
    println!(
        "| {runs} | {ok} | {} | {:.1} | {:.0} | {:.0} | {} | {files}/{} |",
        s.cas_conflicts,
        total,
        pct(&mut lat, 0.5),
        pct(&mut lat, 1.0),
        if errors.is_empty() {
            "-".to_owned()
        } else {
            errors[0].clone()
        },
        ok * 50,
    );
}

async fn e6_race(writers: usize, committers: usize) {
    let r = new_repo("e6").await;
    let done = Arc::new(AtomicBool::new(false));
    let before = r.store().stats();
    let cs: Vec<_> = (0..committers)
        .map(|_| {
            let (r, done) = (r.clone(), done.clone());
            tokio::spawn(async move {
                let mut n = 0;
                while !done.load(Ordering::Relaxed) {
                    match r.commit("main", "periodic", BTreeMap::new()).await {
                        Ok(_) => n += 1,
                        Err(Error::NoChanges(_) | Error::ConcurrentUpdate(_)) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
                n
            })
        })
        .collect();
    let ws: Vec<_> = (0..writers)
        .map(|w| {
            let r = r.clone();
            tokio::spawn(async move {
                let mut acked = Vec::new();
                for i in 0..50 {
                    let p = format!("w{w:02}/f{i:03}");
                    r.put("main", &p, Bytes::from(p.clone())).await.unwrap();
                    acked.push(p);
                }
                acked
            })
        })
        .collect();
    let mut acked = Vec::new();
    for w in ws {
        acked.extend(w.await.unwrap());
    }
    done.store(true, Ordering::Relaxed);
    let mut commits = 0;
    for c in cs {
        commits += c.await.unwrap();
    }
    let _ = r.commit("main", "final", BTreeMap::new()).await;
    let present: HashSet<String> = r
        .list("main", "")
        .await
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    let lost = acked.iter().filter(|p| !present.contains(*p)).count();
    let s = r.store().stats() - before;
    println!(
        "| {writers} | {committers} | {} | {lost} | {commits} | {} |",
        acked.len(),
        s.cas_conflicts
    );
}

async fn e7_batch(n: usize) {
    let payload = Bytes::from_static(b"x");
    // staged path
    let r = new_repo("e7s").await;
    let t = Instant::now();
    futures::stream::iter((0..n).map(|i| {
        let (r, p) = (r.clone(), payload.clone());
        async move { r.put("main", &format!("t/p{i:05}"), p).await.unwrap() }
    }))
    .buffer_unordered(64)
    .collect::<Vec<_>>()
    .await;
    let write_s = t.elapsed().as_secs_f64();
    let before = r.store().stats();
    let t = Instant::now();
    r.commit("main", "staged", BTreeMap::new()).await.unwrap();
    let commit_s = t.elapsed().as_secs_f64();
    let s = r.store().stats() - before;
    println!(
        "| staged put + commit | {n} | {write_s:.2} | {commit_s:.2} | {} |",
        s.requests()
    );
    // direct path
    let r = new_repo("e7d").await;
    let t = Instant::now();
    let entries: Vec<_> = futures::stream::iter((0..n).map(|i| {
        let (r, p) = (r.clone(), payload.clone());
        async move { (format!("t/p{i:05}"), Some(r.upload(p).await.unwrap())) }
    }))
    .buffer_unordered(64)
    .collect()
    .await;
    let write_s = t.elapsed().as_secs_f64();
    let before = r.store().stats();
    let t = Instant::now();
    r.commit_changes(
        "main",
        entries.into_iter().collect(),
        ledge_rs_core::ExpectedHead::Any,
        "direct",
        BTreeMap::new(),
    )
    .await
    .unwrap();
    let commit_s = t.elapsed().as_secs_f64();
    let s = r.store().stats() - before;
    println!(
        "| upload + commit_changes | {n} | {write_s:.2} | {commit_s:.2} | {} |",
        s.requests()
    );
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    e4_costs().await;
    println!(
        "\n## E5: concurrent merges of run branches into main (each run: 50 files; main: 5k files)\n"
    );
    println!(
        "| runs merging at once | succeeded | CAS conflicts (retries) | wall s | p50 merge ms | max merge ms | first error | run files on main |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    for runs in [1, 4, 8, 16, 32] {
        e5_concurrent_merges(runs).await;
    }
    println!("\n## E6: staging race over S3 (each writer: 50 puts)\n");
    println!("| writers | committers | acked | lost | successful commits | CAS conflicts |");
    println!("|---|---|---|---|---|---|");
    for (w, c) in [(8, 1), (8, 3), (32, 3)] {
        e6_race(w, c).await;
    }
    println!("\n## E7: committing N files, staged vs direct (64 concurrent writers)\n");
    println!("| path | files | write phase s | commit s | commit requests |");
    println!("|---|---|---|---|---|");
    for n in [1000, 5000, 20000] {
        e7_batch(n).await;
    }
}
