# Load test on one machine (2026-12-19)

First numbers for #63, from a laptop-class desktop. They show **where the limits are and what they depend on**. They are **not** capacity figures for a production deployment: everything (load generator, ledge-server, object store) ran on one machine, and the store was never a real cloud service. A run against AWS S3 (it costs money, so ask first) and a sizing guide come later.

## Setup

- **Machine:** Intel i7-4790K (4 cores, 8 threads), 14 GB RAM, Ubuntu; SSD and HDD disks.
- **ledge-server:** release build of `main` plus #134 (TCP_NODELAY), one replica, `--auth none` (no per-request authentication cost).
- **Load generator:** [`crates/ledge-rs-client/examples/loadtest.rs`](https://github.com/guarapiche-labs/ledge-rs/blob/main/crates/ledge-rs-client/examples/loadtest.rs), the same HTTP client the CLI and Python use, with N concurrent clients for 15 s per row and 4 KiB objects:
  ```sh
  cargo run --release -p ledge-rs-client --example loadtest -- http://127.0.0.1:8080 15 1 8 32 64
  ```
  | Scenario | One operation |
  | --- | --- |
  | `read` | `get` of a random object among 2,000 committed ones |
  | `stat` | `stat` of the same (metadata only) |
  | `write` | `put` of one object, each client on its own branch |
  | `commit` | 10 `put`s on the client's branch, then a commit |
  | `run` | a pipeline run: create a branch, 10 `put`s, commit, **merge into `main`** (every client merges into the same branch), delete the branch |

## Results

### Local-disk store (`--storage <dir>`, SSD)

| scenario | clients | ops/s | p50 ms | p95 ms | p99 ms | errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| read | 1 | 1026 | 1.3 | 1.6 | 1.6 | 0 |
| read | 8 | 19284 | 0.4 | 0.6 | 0.9 | 0 |
| read | 32 | 20844 | 1.5 | 2.4 | 3.0 | 0 |
| read | 64 | 20693 | 3.0 | 5.2 | 6.6 | 0 |
| stat | 1 | 1284 | 1.0 | 1.2 | 1.3 | 0 |
| stat | 8 | 27802 | 0.3 | 0.4 | 0.6 | 0 |
| stat | 32 | 33004 | 0.9 | 1.6 | 2.0 | 0 |
| stat | 64 | 33494 | 1.8 | 3.3 | 4.1 | 0 |
| write | 1 | 2217 | 0.4 | 0.8 | 1.2 | 0 |
| write | 8 | 10611 | 0.7 | 1.1 | 2.0 | 0 |
| write | 32 | 11588 | 2.5 | 4.2 | 7.0 | 0 |
| write | 64 | 10908 | 5.2 | 10.1 | 17.4 | 0 |
| commit | 1 | 28 | 36.0 | 48.1 | 89.7 | 0 |
| commit | 8 | 319 | 21.9 | 48.0 | 67.0 | 0 |
| commit | 32 | 729 | 37.1 | 74.3 | 152.4 | 0 |
| commit | 64 | 692 | 79.8 | 184.0 | 331.3 | 0 |
| run | 1 | 28 | 38.2 | 56.8 | 72.9 | 0 |
| run | 8 | 75 | 37.5 | 174.1 | 1677.7 | 0 |
| run | 32 | 83 | 40.1 | 1888.6 | 7645.5 | 1 |
| run | 64 | 85 | 44.1 | 4504.8 | 10996.0 | 2 |

### RustFS 1.0.7 (S3) with data on disk

| scenario | clients | ops/s | p50 ms | p95 ms | p99 ms | errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| read | 1 | 228 | 5.3 | 5.8 | 6.2 | 0 |
| read | 8 | 4506 | 1.7 | 2.4 | 2.9 | 0 |
| read | 32 | 5654 | 5.5 | 8.0 | 9.4 | 0 |
| read | 64 | 6057 | 10.4 | 14.8 | 17.0 | 0 |
| stat | 1 | 380 | 3.4 | 3.8 | 4.1 | 0 |
| stat | 8 | 6457 | 1.2 | 1.7 | 2.0 | 0 |
| stat | 32 | 8074 | 3.9 | 5.8 | 6.9 | 0 |
| stat | 64 | 8611 | 7.3 | 10.8 | 12.6 | 0 |
| write | 1 | 46 | 20.0 | 25.0 | 206.5 | 0 |
| write | 8 | 117 | 17.1 | 505.6 | 765.5 | 0 |
| write | 32 | 212 | 59.9 | 106.0 | 2937.8 | 0 |
| write | 64 | 145 | 123.0 | 3285.2 | 3744.9 | 0 |
| commit | 1 | 3 | 254.8 | 360.3 | 3104.9 | 0 |
| commit | 8 | 11 | 260.3 | 3263.3 | 3554.1 | 0 |
| commit | 32 | 13 | 824.7 | 7151.3 | 7178.2 | 0 |
| commit | 64 | 12 | 5272.0 | 5402.7 | 5411.4 | 0 |
| run | 1 | 2 | 327.9 | 2678.7 | 3047.7 | 0 |
| run | 8 | 6 | 473.4 | 3878.5 | 3942.9 | 0 |
| run | 32 | 4 | 5551.2 | 17773.0 | 18689.2 | 0 |
| run | 64 | 3 | 21689.6 | 23956.2 | 24154.3 | 0 |

### RustFS with data in memory (tmpfs), before the TCP_NODELAY fix

The same scenarios, as a reference for a store without durable writes. This run predates #134. The S3 backend didn't show the 42 ms stall, but the row isn't strictly comparable with the others.

| scenario | clients | ops/s | p50 ms | p95 ms | p99 ms | errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| read | 1 | 318 | 2.8 | 5.6 | 5.9 | 0 |
| read | 8 | 4584 | 1.7 | 2.4 | 2.9 | 0 |
| read | 32 | 5813 | 5.4 | 7.7 | 9.1 | 0 |
| read | 64 | 6181 | 10.2 | 14.5 | 16.8 | 0 |
| stat | 1 | 617 | 0.8 | 3.6 | 3.9 | 0 |
| stat | 8 | 6497 | 1.2 | 1.7 | 2.0 | 0 |
| stat | 32 | 8223 | 3.8 | 5.7 | 6.8 | 0 |
| stat | 64 | 8711 | 7.2 | 10.7 | 12.6 | 0 |
| write | 1 | 290 | 2.6 | 9.9 | 12.1 | 0 |
| write | 8 | 1786 | 4.4 | 5.5 | 6.4 | 0 |
| write | 32 | 2269 | 13.9 | 18.4 | 20.9 | 0 |
| write | 64 | 2377 | 26.6 | 34.8 | 38.9 | 0 |
| commit | 1 | 16 | 43.5 | 144.4 | 156.3 | 0 |
| commit | 8 | 127 | 62.3 | 68.6 | 78.5 | 0 |
| commit | 32 | 162 | 197.4 | 215.9 | 223.5 | 0 |
| commit | 64 | 165 | 383.5 | 432.9 | 471.2 | 0 |
| run | 1 | 12 | 61.1 | 177.3 | 183.7 | 0 |
| run | 8 | 63 | 79.9 | 244.0 | 984.8 | 0 |
| run | 32 | 50 | 151.0 | 3023.8 | 5836.9 | 0 |
| run | 64 | 37 | 377.4 | 6936.3 | 9883.1 | 0 |

## Findings

1. **A 40 ms stall on every small response, now fixed (#134).** Before TCP_NODELAY, every 4 KiB read from the local store took 42 ms (24 reads/s with one client, 1,527 with 64). After the fix: 1,026 reads/s with one client and about 20,000 with 8 or more.
2. **Reads and metadata scale with clients until the machine is saturated.** About 20,000 reads/s and 33,000 `stat`s/s on the local store; about 6,000 reads/s and 8,600 `stat`s/s through RustFS. In both cases the generator, the server and the store share the 4 cores, so the server's own limit is higher. ledge-server is stateless, so reads scale out with replicas.
3. **Writes are bound by the store's durability.** The same `put` costs about 0.4 ms on the local store, about 3 ms on RustFS with data in memory, and **about 20 ms on RustFS with data on disk**, with multi-second p99 stalls (fsync on this disk). Commits do several dependent storage round trips (staging records, tree nodes, the commit, the branch ref), so they follow the store's write latency: 36 ms locally, about 250 ms on RustFS on disk.
4. **Merging many runs into one branch doesn't scale and isn't fair (#135).** Every merge is a compare-and-swap on the destination ref. With 8 or more concurrent runs, throughput stays flat (75–85 runs/s on the local store) while p99 latency grows to 1.7 s (8), 7.6 s (32) and 11 s (64), and a few merges fail after their retries (`503 concurrent-update`: 1 at 32 clients, 2 at 64). On the slow store, 64 concurrent runs had a p50 of 22 s.

## What this means for users (preliminary)

- Size the **object store** first: write and commit latency come from it, not from ledge-server's CPU.
- Add **replicas for read-heavy workloads** (notebooks, dashboards, the UI).
- **Avoid dozens of pipelines merging into the same branch at the same instant.** Fan in through intermediate branches, or serialize merges in the orchestrator, until #135 improves fairness.

## Not covered yet

AWS S3 and Azure (network latency and request limits instead of a local disk); authentication cost (access keys use Argon2, which is cached per key; OIDC verifies a JWT); large objects (streaming throughput); multiple replicas; long-running memory use.
