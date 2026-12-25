# The merge queue with two replicas, on one machine (2026-12-25)

What routing between replicas ([design 0019](../design/0019-merge-queue.md), "Several replicas"; #340) changes when many merges hit one branch through **two** `ledge-server` replicas. This follows the [one-replica measurement](2026-12-24-merge-queue-local.md) of the day before, with the same load test and scenarios, on the same machine. As there, the numbers show **where the limits are and what they depend on**. They are not capacity figures: the load generator, both replicas and the store share one machine, and the store is a local disk.

## Setup

- **Machine:** Intel i7-4790K (4 cores, 8 threads), 14 GB RAM, Ubuntu, SSD.
- **ledge-server:** a release build of `main` at `7822f9c`, which has the merge queue (#334), its server flags (#337) and routing (#340), with default limits and `--auth none`.
- **Two replicas:** two rootless `podman` containers on one network, both with the same network alias (`ledge-peers`), as a headless Service gives pods one DNS name. Both use one storage directory on the SSD (`LocalStore`, whose compare-and-swap is a file lock, so the replicas race on it as on S3). The load generator reaches them through published ports. Three configurations:
  - **one replica:** container A only, for reference;
  - **two, routing off:** A and B without `--peers`. Each has its own queue, and their publishers race on the branch's compare-and-swap;
  - **two, routing on:** A and B with `--peers ledge-peers --pod-ip <its address>`. Each branch's merges go to the replica that owns it.
- **Load generator:** [`crates/ledge-rs-client/examples/loadtest.rs`](https://github.com/guarapiche-labs/ledge-rs/blob/main/crates/ledge-rs-client/examples/loadtest.rs), 10 s per row. It now takes several server URLs, comma-separated, and worker `w` uses URL `w mod n`, as a load balancer would spread them:
  ```sh
  LEDGE_LOADTEST_SCENARIOS=run,burst loadtest http://127.0.0.1:8281,http://127.0.0.1:8282 10 1 8 32 50 64
  ```
  `run` and `burst` are as in the [one-replica note](2026-12-24-merge-queue-local.md): continuous pipeline runs that each merge into `main`, and rounds of `N` prepared runs that all merge into `main` at once.
- **Each replica, in short:**
  ```sh
  podman network create --subnet 10.89.77.0/24 ledge-lt
  podman run -d --name lt-a --network ledge-lt --ip 10.89.77.11 --network-alias ledge-peers \
    -p 127.0.0.1:8281:8181 -p 127.0.0.1:9291:9090 \
    -v ./bin:/opt/ledge:ro -v /etc/ssl/certs:/etc/ssl/certs:ro -v "$DATA:/data" \
    ubuntu:26.04 /opt/ledge/ledge-server --listen 0.0.0.0:8181 --metrics-listen 0.0.0.0:9090 \
    --storage /data --auth none --peers ledge-peers --pod-ip 10.89.77.11   # routing on
  ```
  The second replica is the same with `lt-b`, `10.89.77.12` and ports `8282`/`9292`. Without routing, the last line ends at `--auth none`.
- Every configuration ran twice. The tables show the first run. The second agreed within about 10%, except the tails without routing, which varied between 2 s and 11 s (see finding 1).

The published ports go through rootless networking (`pasta`), which adds a few milliseconds per request. A pipeline run makes about 14 requests, so one client's `run` costs about 50 ms here, against 20 ms on the host the day before. Compare rows within this note, not with the earlier one.

## Results

### `run`: continuous pipeline runs merging into one branch

| Clients | One replica: runs/s | p99 | Two, routing off: runs/s | p50 | p99 | Two, routing on: runs/s | p50 | p99 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 22 | 90 ms | 21 | 53 ms | 69 ms | 21 | 52 ms | 68 ms |
| 8 | 136 | 123 ms | 94 | 44 ms | 170 ms | 134 | 58 ms | 136 ms |
| 32 | 122 | 494 ms | 128 | 129 ms | **10,486 ms** | 124 | 247 ms | **484 ms** |
| 50 | 121 | 741 ms | 116 | 210 ms | **8,097 ms** | 119 | 394 ms | **691 ms** |
| 64 | 121 | 1,016 ms | 113 | 276 ms | **6,589 ms** | 123 | 481 ms | **904 ms** |

### `burst`: N merges into one branch at once

| Clients | One replica: merges/s | p99 | Two, routing off: merges/s | p50 | p99 | Two, routing on: merges/s | p50 | p99 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 77 | 26 ms | 76 | 13 ms | 29 ms | 83 | 12 ms | 25 ms |
| 8 | 285 | 46 ms | 167 | 25 ms | 90 ms | 268 | 23 ms | 59 ms |
| 32 | 421 | 266 ms | 267 | 69 ms | 312 ms | 409 | 52 ms | 287 ms |
| 50 | 468 | 338 ms | 378 | 81 ms | 273 ms | 417 | 72 ms | 355 ms |
| 64 | 499 | 271 ms | 374 | 113 ms | 339 ms | 507 | 83 ms | 226 ms |

No row had a failed operation.

### Batches (second run, from each replica's `/metrics`)

| Scenario, clients | Routing off: merges per batch | Batches published by A / B | Routing on: merges per batch | Batches by A / B |
| --- | ---: | ---: | ---: | ---: |
| `run`, 32 | 5.8 | 5 / 232 | 13.2 | 97 / 0 |
| `run`, 64 | 12.4 | 91 / 3 | 28.6 | 45 / 0 |
| `burst`, 32 | 6.2 | 129 / 129 | 9.8 | 0 / 189 |
| `burst`, 64 | 12.1 | 88 / 87 | 16.3 | 0 / 118 |

With routing, `ledge_merge_forwarded_total{result="forwarded"}` was 3,878 on one replica and 2,379 on the other over the first run. Each load-test level uses a new repository, and the owner of `(repo, main)` differs between them, so both replicas forward.

## Findings

1. **Without routing, one replica starves the other.** In continuous `run`s with 32 or more clients, one replica published almost every batch (232 against 5), and the other's merges waited: a p99 of **6.6–10.5 s**, and up to 10.9 s in the second run. This happened even though the median stayed low. The likely cause is in the code: the publisher that just won keeps the new head and goes straight on to its next batch. The other has to back off (up to 500 ms) and read the branch again after each lost compare-and-swap, so it tends to lose again. With routing, p99 is **0.5–0.9 s**, the same as one replica.
2. **Routing restores one replica's batching.** With routing, all of a branch's merges are published by one replica, so batches are as large as with one replica (28.6 merges per batch at 64 clients, against 12.4 without). Burst throughput is back to one replica's, 410–510 merges/s, against 270–380 without routing.
3. **Bursts have no long tail either way, here.** On a local disk a lost compare-and-swap is cheap, and a burst ends before starvation sets in: p99 stays at 0.2–0.35 s with or without routing. The previous session's handover expected the two-replica burst p99 to drop from about 1.4 s toward 0.3 s with routing. Here it was already about 0.3 s without routing. A gap like that needs a store where a write costs 20–30 ms, as on S3 (see below).
4. **Forwarding costs one hop.** With one client, routing on and off are the same, about 52 ms per run and 12 ms per merge. At 8 clients, routing's median is slightly higher (58 against 44 ms for `run`), since half the merges take a second hop. Its tail is lower.
5. **No failures in any configuration.** Every run and every merge succeeded, with routing on or off. Routing stays an optimization: without it, merges are slower, not wrong.

## What this means for users (preliminary)

- **Keep routing on with more than one replica.** That is the chart's default (`routing.enabled`, whenever `replicaCount > 1` or the HPA is on), and this is the measurement behind it. Without routing, a busy branch's merges can wait seconds on the replica that keeps losing.
- **The same starvation applies to separate processes** that merge into one branch without a server: several `ledge` or Python processes using the store directly each have their own queue, like replicas without routing (design 0019, "Python threads"). Under sustained merging into one branch, send the merges through `ledge-server`, or through one process. #368 tracks making a losing publisher fairer.

## Not covered yet

- AWS S3, RustFS and Azure, where a compare-and-swap costs 20–30 ms and starvation should be worse without routing. A run on S3 costs money, so it waits for approval.
- More than two replicas, and a replica joining or leaving during the load (ownership moves for about `1/n` of the branches).
- A real Kubernetes Service and ingress in front of the replicas. The kind e2e checks that routing works there, not how fast it is.
