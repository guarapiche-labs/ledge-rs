# The merge queue under load, on one machine (2026-12-24)

What the merge queue ([design 0019](../design/0019-merge-queue.md), #135) changes when many merges hit one branch through `ledge-server`. It's measured with the load test's new `burst` scenario and the existing `run` scenario, on the same machine as the [first load test](2026-12-19-load-test-local.md). As there, these numbers show **where the limits are and what they depend on**. They are not capacity figures: the load generator, the server and the store share one machine, and the store is a local disk, not a cloud service.

## Setup

- **Machine:** Intel i7-4790K (4 cores, 8 threads), 14 GB RAM, Ubuntu, SSD.
- **ledge-server:** release builds, one replica, `--auth none`, `--storage <dir>` on the SSD:
  - **before:** `main` at `c7aa40e` (no queue);
  - **after:** the same, plus the merge queue (#334), with its default limits.
- **Load generator:** [`crates/ledge-rs-client/examples/loadtest.rs`](https://github.com/guarapiche-labs/ledge-rs/blob/main/crates/ledge-rs-client/examples/loadtest.rs), 10 s per row:
  ```sh
  LEDGE_LOADTEST_SCENARIOS=run,burst cargo run --release -p ledge-rs-client --example loadtest -- http://127.0.0.1:8181 10 1 8 32 50 64
  ```
  | Scenario | One operation |
  | --- | --- |
  | `run` | a pipeline run: create a branch, 10 `put`s, commit, merge into `main`, delete the branch. Every client merges into `main`, continuously |
  | `burst` | the end of a partitioned job (#264, question 4): `N` runs are prepared (a branch, 10 objects, a commit each), then all `N` merge into `main` at the same instant. Rounds repeat for 10 s. The latency is per merge, and ops/s counts merges over the time spent merging |

## Results

### `burst`: N merges into one branch at once

| Clients | Before: merges/s | p50 | p99 | Failed | After: merges/s | p50 | p99 | Failed |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 104 | 10 ms | 20 ms | 0 | 88 | 11 ms | 26 ms | 0 |
| 8 | 57 | 46 ms | 243 ms | 0 | 312 | 18 ms | 55 ms | 0 |
| 32 | 57 | 115 ms | 688 ms | 0 | 453 | 43 ms | 221 ms | 0 |
| 50 | 50 | 191 ms | 1,054 ms | 0 | **460** | 65 ms | **395 ms** | 0 |
| 64 | 51 | 302 ms | 1,548 ms | 0 | 460 | 91 ms | 451 ms | 0 |

### `run`: continuous pipeline runs merging into one branch

| Clients | Before: runs/s | p50 | p99 | Failed | After: runs/s | p50 | p99 | Failed |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 22 | 53 ms | 61 ms | 0 | 53 | 20 ms | 37 ms | 0 |
| 8 | 76 | 39 ms | 1,952 ms | 0 | 139 | 56 ms | 103 ms | 0 |
| 32 | 83 | 38 ms | 6,605 ms | 0 | 104 | 268 ms | 1,547 ms | 0 |
| 50 | 83 | 42 ms | 7,663 ms | 0 | 83 | 514 ms | 957 ms | 0 |
| 64 | 75 | 49 ms | 9,645 ms | 0 | 121 | 488 ms | 969 ms | 0 |

## Findings

1. **A branch takes 9× more merges in a burst.** Before the queue, a burst plateaus at about 50–57 merges/s, whatever the number of clients: every merge is its own compare-and-swap, and losers redo the whole merge. With the queue, the same branch takes about **460 merges/s**, because batches of up to 32 merges share one compare-and-swap. A 50-merge burst has a p99 of **0.4 s instead of 1.1 s**.
2. **The tail stops growing with the load.** Under continuous runs, p99 at 64 clients drops from **9.6 s to 1.0 s**. Before, a few unlucky merges lost the race again and again. Now merges are published in arrival order, so the latency is spread evenly: p50 rises (merges wait their turn) while p99 falls by 10×.
3. **One merge alone costs the same.** With one client, a merge publishes at once with no added delay (11 ms vs 10 ms; the difference is noise between runs).
4. **The first server run found a bug, now fixed in #334.** A batch had kept its own unstored commits in the shared, bounded commit cache. Under the server's load, the cache evicted or refused some, and about 2% of merges failed with `not found: commit`. The batch now keeps them in a map of its own. The numbers above are from the fixed build, with no failures in any row.

## What this means for users (preliminary)

- **The "spread work over branches" advice for merges is no longer needed at these rates.** A partitioned job with about 50 runs can merge every run straight into its target branch. Each run still gets its own commit, with its own message and author.
- **On S3**, where every write costs about 20–30 ms instead of under 1 ms, expect fewer merges per batch-second but the same shape. The queue's design targets (at least 50 merges/s sustained, a 50-merge burst under 2 s p99) are met on the S3-like test store (#324, #334). A run against S3 itself costs money, so it waits for approval.

## Not covered yet

- AWS S3, RustFS and Azure.
- Several replicas: each replica has its own queue, and they race on the compare-and-swap until routing (design 0019, PR 6) sends each branch to one replica. Measured since: [two replicas, with and without routing](2026-12-25-merge-queue-two-replicas.md).
- The server's metrics and limits as flags (PR 4).
