//! Load test for a running ledge-server (#63): concurrent clients doing what
//! pipelines do, through the same HTTP client the CLI and Python use.
//!
//! ```sh
//! cargo run --release -p ledge-rs-client --example loadtest -- http://127.0.0.1:8080 [seconds] [concurrency...]
//! ```
//!
//! Needs a server with `--auth none` (or `LEDGE_ACCESS_KEY_ID` /
//! `LEDGE_SECRET_ACCESS_KEY` for an admin). Creates repositories named
//! `load-<scenario>-<n>`; delete them afterwards.
//!
//! Scenarios, each run for `seconds` at every concurrency level:
//! - `read`:   `get` of random 4 KiB objects among 2,000 committed ones;
//! - `stat`:   `stat` of the same (metadata only);
//! - `write`:  `put` of 4 KiB objects, each worker on its own branch;
//! - `commit`: each worker puts 10 objects on its branch and commits;
//! - `run`:    a pipeline run: create a branch, put 10 objects, commit, merge
//!   into `main` (all workers merge into the same branch, so this measures
//!   contention on one ref).
#![allow(
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ledge_rs_client::{Client, Credentials};
use ledge_rs_core::{MergeOptions, ObjectOptions, Repo};

const OBJECTS: usize = 2_000;
const SIZE: usize = 4096;

#[derive(Clone, Copy, Debug)]
enum Scenario {
    Read,
    Stat,
    Write,
    Commit,
    Run,
}

impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Scenario::Read => "read",
            Scenario::Stat => "stat",
            Scenario::Write => "write",
            Scenario::Commit => "commit",
            Scenario::Run => "run",
        }
    }
}

fn payload(i: usize) -> Bytes {
    let mut v = vec![0u8; SIZE];
    for (j, b) in v.iter_mut().enumerate() {
        *b = u8::try_from((i * 31 + j) % 251).unwrap_or(0);
    }
    Bytes::from(v)
}

/// A cheap deterministic generator, one per worker.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

async fn setup(client: &Client, name: &str, populate: bool) -> Arc<dyn Repo> {
    let r = client.create_repo(name, "main").await.expect("create repo");
    r.set_protected_branches(vec![]).await.expect("unprotect");
    if populate {
        let opts = ObjectOptions::default();
        let mut tasks = Vec::new();
        let r = Arc::new(r);
        for chunk in 0..16 {
            let r = r.clone();
            let opts = opts.clone();
            tasks.push(tokio::spawn(async move {
                for i in (chunk..OBJECTS).step_by(16) {
                    r.put("main", &format!("data/{i:05}.bin"), payload(i), &opts)
                        .await
                        .expect("put");
                }
            }));
        }
        for t in tasks {
            t.await.expect("populate");
        }
        r.commit("main", "load-test data", BTreeMap::new(), None)
            .await
            .expect("commit");
        return r;
    }
    Arc::new(r)
}

struct Result {
    ops: usize,
    errors: usize,
    latencies: Vec<Duration>,
    elapsed: Duration,
}

async fn run(repo: Arc<dyn Repo>, scenario: Scenario, workers: usize, secs: u64) -> Result {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let errors = Arc::new(AtomicUsize::new(0));
    let start = Instant::now();
    let mut tasks = Vec::new();
    for w in 0..workers {
        let repo = repo.clone();
        let errors = errors.clone();
        tasks.push(tokio::spawn(async move {
            let mut lat = Vec::new();
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (w as u64 + 1));
            let branch = format!("w{w}-{}", scenario.name());
            if matches!(scenario, Scenario::Write | Scenario::Commit) {
                repo.create_branch(&branch, "main").await.expect("branch");
            }
            let opts = ObjectOptions::default();
            let mut n = 0usize;
            while Instant::now() < deadline {
                let t = Instant::now();
                let ok = match scenario {
                    Scenario::Read => {
                        let i = usize::try_from(rng.next()).unwrap_or(0) % OBJECTS;
                        repo.get("main", &format!("data/{i:05}.bin")).await.is_ok()
                    }
                    Scenario::Stat => {
                        let i = usize::try_from(rng.next()).unwrap_or(0) % OBJECTS;
                        repo.stat("main", &format!("data/{i:05}.bin")).await.is_ok()
                    }
                    Scenario::Write => repo
                        .put(&branch, &format!("out/{n:06}.bin"), payload(n), &opts)
                        .await
                        .is_ok(),
                    Scenario::Commit => {
                        let mut ok = true;
                        for k in 0..10 {
                            ok &= repo
                                .put(
                                    &branch,
                                    &format!("out/{n:06}-{k}.bin"),
                                    payload(n + k),
                                    &opts,
                                )
                                .await
                                .is_ok();
                        }
                        ok && repo
                            .commit(&branch, "batch", BTreeMap::new(), None)
                            .await
                            .is_ok()
                    }
                    Scenario::Run => {
                        let b = format!("run-{w}-{n}");
                        let mut ok = repo.create_branch(&b, "main").await.is_ok();
                        for k in 0..10 {
                            ok &= repo
                                .put(&b, &format!("runs/{w}/{n}/{k}.bin"), payload(n + k), &opts)
                                .await
                                .is_ok();
                        }
                        ok &= repo.commit(&b, "run", BTreeMap::new(), None).await.is_ok();
                        ok &= repo
                            .merge(&b, "main", &MergeOptions::default(), None)
                            .await
                            .is_ok();
                        ok && repo.delete_branch(&b).await.is_ok()
                    }
                };
                if ok {
                    lat.push(t.elapsed());
                } else {
                    errors.fetch_add(1, Ordering::Relaxed);
                }
                n += 1;
            }
            lat
        }));
    }
    let mut latencies = Vec::new();
    for t in tasks {
        latencies.extend(t.await.expect("worker"));
    }
    let elapsed = start.elapsed();
    latencies.sort();
    Result {
        ops: latencies.len(),
        errors: errors.load(Ordering::Relaxed),
        latencies,
        elapsed,
    }
}

fn pct(l: &[Duration], p: f64) -> f64 {
    if l.is_empty() {
        return f64::NAN;
    }
    let i = ((l.len() - 1) as f64 * p).round() as usize;
    l[i].as_secs_f64() * 1000.0
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let base = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "http://127.0.0.1:8080".into());
    let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(20);
    let levels: Vec<usize> = if args.len() > 3 {
        args[3..].iter().filter_map(|s| s.parse().ok()).collect()
    } else {
        vec![1, 8, 32, 64]
    };
    let client = Client::new(&base, Credentials::from_env()).expect("client");
    let tag = std::process::id();
    println!("| scenario | clients | ops/s | p50 ms | p95 ms | p99 ms | errors |");
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    let read_repo = setup(&client, &format!("load-read-{tag}"), true).await;
    for scenario in [
        Scenario::Read,
        Scenario::Stat,
        Scenario::Write,
        Scenario::Commit,
        Scenario::Run,
    ] {
        for &workers in &levels {
            let repo = match scenario {
                Scenario::Read | Scenario::Stat => read_repo.clone(),
                _ => {
                    setup(
                        &client,
                        &format!("load-{}-{workers}-{tag}", scenario.name()),
                        false,
                    )
                    .await
                }
            };
            let r = run(repo, scenario, workers, secs).await;
            println!(
                "| {} | {workers} | {:.0} | {:.1} | {:.1} | {:.1} | {} |",
                scenario.name(),
                r.ops as f64 / r.elapsed.as_secs_f64(),
                pct(&r.latencies, 0.50),
                pct(&r.latencies, 0.95),
                pct(&r.latencies, 0.99),
                r.errors
            );
        }
    }
}
