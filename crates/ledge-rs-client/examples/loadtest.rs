//! Load test for a running ledge-server (#63): concurrent clients doing what
//! pipelines do, through the same HTTP client the CLI and Python use.
//!
//! ```sh
//! cargo run --release -p ledge-rs-client --example loadtest -- http://127.0.0.1:8080 [seconds] [concurrency...]
//! LEDGE_LOADTEST_SCENARIOS=burst cargo run ...   # only some scenarios (comma-separated)
//! ```
//!
//! Several replicas: pass their URLs comma-separated
//! (`http://127.0.0.1:8281,http://127.0.0.1:8282`). Worker `w` uses URL
//! `w mod n`, as a load balancer would spread them.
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
//!   contention on one ref);
//! - `burst`:  the end of a partitioned job (#264, question 4): `N` runs are
//!   prepared (branch, 10 objects, commit), then all `N` merge into `main` at
//!   the same instant. Rounds repeat for `seconds`; the latency is per merge,
//!   and ops/s counts merges over the time spent merging (design 0019).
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
    Burst,
}

impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Scenario::Read => "read",
            Scenario::Stat => "stat",
            Scenario::Write => "write",
            Scenario::Commit => "commit",
            Scenario::Run => "run",
            Scenario::Burst => "burst",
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

/// The same repository through every server URL; worker `w` uses `w mod n`.
#[derive(Clone)]
struct Repos(Vec<Arc<dyn Repo>>);

impl Repos {
    async fn open(clients: &[Client], first: Arc<dyn Repo>, name: &str) -> Self {
        let mut all = vec![first];
        for c in &clients[1..] {
            all.push(Arc::new(c.repo(name).await.expect("open repo")) as Arc<dyn Repo>);
        }
        Self(all)
    }

    fn of(&self, worker: usize) -> Arc<dyn Repo> {
        self.0[worker % self.0.len()].clone()
    }
}

async fn run(repos: Repos, scenario: Scenario, workers: usize, secs: u64) -> Result {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let errors = Arc::new(AtomicUsize::new(0));
    let start = Instant::now();
    let mut tasks = Vec::new();
    for w in 0..workers {
        let repo = repos.of(w);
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
                    Scenario::Burst => unreachable!("bursts run in `burst`"),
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

/// Prepare `n` run branches for burst round `round`: a branch from `main`,
/// 10 objects, a commit.
async fn prepare_runs(repos: &Repos, round: usize, n: usize) -> Vec<String> {
    let tasks: Vec<_> = (0..n)
        .map(|w| {
            let repo = repos.of(w);
            tokio::spawn(async move {
                let b = format!("burst-{round}-{w}");
                repo.create_branch(&b, "main").await.expect("branch");
                let opts = ObjectOptions::default();
                for k in 0..10 {
                    let path = format!("bursts/{round}/{w}/{k}.bin");
                    repo.put(&b, &path, payload(w + k), &opts)
                        .await
                        .expect("put");
                }
                repo.commit(&b, "run", BTreeMap::new(), None)
                    .await
                    .expect("commit");
                b
            })
        })
        .collect();
    let mut out = Vec::new();
    for t in tasks {
        out.push(t.await.expect("prepare"));
    }
    out
}

/// The `burst` scenario: rounds of `workers` merges released together.
async fn burst(repos: Repos, workers: usize, secs: u64) -> Result {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let (mut latencies, mut errors, mut merging) = (Vec::new(), 0, Duration::ZERO);
    let mut round = 0;
    loop {
        let branches = prepare_runs(&repos, round, workers).await;
        let start = Arc::new(tokio::sync::Barrier::new(workers));
        let t0 = Instant::now();
        let tasks: Vec<_> = branches
            .iter()
            .cloned()
            .enumerate()
            .map(|(w, b)| {
                let (repo, start) = (repos.of(w), start.clone());
                tokio::spawn(async move {
                    start.wait().await;
                    let t = Instant::now();
                    let res = repo.merge(&b, "main", &MergeOptions::default(), None).await;
                    if let Err(e) = &res {
                        eprintln!("burst: merging {b}: {e}");
                    }
                    (t.elapsed(), res.is_ok())
                })
            })
            .collect();
        for t in tasks {
            match t.await.expect("merge") {
                (d, true) => latencies.push(d),
                (_, false) => errors += 1,
            }
        }
        merging += t0.elapsed();
        for (w, b) in branches.iter().enumerate() {
            let _ = repos.of(w).delete_branch(b).await;
        }
        round += 1;
        if Instant::now() >= deadline {
            break;
        }
    }
    latencies.sort();
    Result {
        ops: latencies.len(),
        errors,
        latencies,
        elapsed: merging,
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
    let clients: Vec<Client> = base
        .split(',')
        .map(|b| Client::new(b.trim(), Credentials::from_env()).expect("client"))
        .collect();
    let client = &clients[0];
    let tag = std::process::id();
    println!("| scenario | clients | ops/s | p50 ms | p95 ms | p99 ms | errors |");
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    let only = std::env::var("LEDGE_LOADTEST_SCENARIOS").ok();
    let chosen: Vec<Scenario> = [
        Scenario::Read,
        Scenario::Stat,
        Scenario::Write,
        Scenario::Commit,
        Scenario::Run,
        Scenario::Burst,
    ]
    .into_iter()
    .filter(|s| {
        only.as_deref()
            .is_none_or(|o| o.split(',').any(|n| n.trim() == s.name()))
    })
    .collect();
    let needs_data = chosen
        .iter()
        .any(|s| matches!(s, Scenario::Read | Scenario::Stat));
    let read_repo = if needs_data {
        let name = format!("load-read-{tag}");
        let first = setup(client, &name, true).await;
        Some(Repos::open(&clients, first, &name).await)
    } else {
        None
    };
    for scenario in chosen {
        for &workers in &levels {
            let repo = match scenario {
                Scenario::Read | Scenario::Stat => read_repo.clone().expect("populated"),
                _ => {
                    let name = format!("load-{}-{workers}-{tag}", scenario.name());
                    let first = setup(client, &name, false).await;
                    Repos::open(&clients, first, &name).await
                }
            };
            let r = match scenario {
                Scenario::Burst => burst(repo, workers, secs).await,
                _ => run(repo, scenario, workers, secs).await,
            };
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
