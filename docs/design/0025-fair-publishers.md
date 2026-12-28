# Fair turns between merge publishers that race on one branch

- **Status:** Implemented (#368), except GC's cleanup of old requests. [As built](#as-built) lists what differs from the text
- **Date:** 2026-12-25
- **Crates:** `ledge-rs-core` (`repo/publish.rs`, `repo/queue.rs`)
- **Issue:** [#368](https://github.com/guarapiche-labs/ledge-rs/issues/368); follows [design 0019](0019-merge-queue.md) ("Several replicas")

## Problem

The merge queue (design 0019) serializes merges into a branch **within one process**. Routing sends every merge of a branch to one replica, so in a cluster there is normally one publisher per branch. Where routing isn't in play, several publishers race on the branch's compare-and-swap:
- several processes on the same store without a server (Python jobs, `ledge` scripts, Rust services);
- replicas while their peer sets disagree (a rollout, a scale-up);
- a server without `--peers`.

That is correct, but **not fair: one publisher starves the others.**
- **Through `ledge-server`** (#369): two replicas without routing, continuous merges into `main`. One published 232 batches and the other 5, and the second's merges waited up to **10.9 s** at p99.
- **On the S3-like test store** (`SlowStore`, 15 ms reads and 30 ms writes): two `Repository` handles opened separately, each with its own queue, and 32 workers each running branch, write, commit, merge, for 10 s, release build:

| Handles | Handle | Merges | p50 | p99 | Batches | Lost CASes |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 0 | 410 | 344 ms | 1.18 s | 27 | 0 |
| 2 | 0 | 252 | 283 ms | 0.70 s | 45 | 0 |
| 2 | 1 | **16** | **11.5 s** | **11.6 s** | 2 | 13 |

The second handle's first batch lost the compare-and-swap 13 times and took the whole run to land. Its other merges waited behind it.

**Why.** After a successful compare-and-swap, a publisher keeps the head it published and starts its next batch at once, with no read. A publisher that lost must back off (up to 500 ms), read the branch, rebase its batch, store the new commits and try again. That cycle is several store round trips longer than the winner's, so the winner gets there first again. Nothing in the protocol ever lets the loser have a turn.

**Two quick fixes don't work.** Both were tried on the same test, by hand:
- **A shorter backoff for the loser** (0–10 ms) changed nothing: the loser still got 16 merges, with a p99 of 11.1 s. The backoff isn't the long part of its cycle.
- **The winner pausing after each batch** (60 ms, or 120 ms) only swapped the roles: whichever publisher lost first starved, in both variants.

Target: v0.2, after #370. Not breaking, and no format change.

## Design: turn requests

A publisher that keeps losing **asks for a turn**. Publishers check for requests as part of each batch's existing round of writes, so asking costs nothing when nobody races. A publisher that sees a request **yields once** after its next successful compare-and-swap, until the branch moves or a short timeout.

### Requests

```
_ledge/queue/<branch-hash>/<publisher-id>-<request-ulid>     (empty body)
```

- **`<branch-hash>`** is the first 32 hex characters of `BLAKE3(branch name)`, so branch names never become key segments. **`<publisher-id>`** is a ULID drawn once per repository handle's shared state (the cache namespace of #193 is only unique within a process, so it can't serve). **`<request-ulid>`** is drawn once per batch that asks, and replaced on renewal (below).
- **Everything is in the key.** A LIST returns keys, not bodies, so an empty body is what makes a check cost one LIST and no GET.
- **Placement:** `_ledge/queue/`, a new operational prefix (ADR 0010, section 2). Nothing durable depends on it: a lost or stale request only costs fairness, never correctness.
- A publisher **writes** its request after **two** compare-and-swaps lost in a row for the same batch. It **deletes** it once that batch has landed or given up.
- **Renewal:** if the same batch is still retrying **1.5 s** after its request was written, the publisher rotates it: it puts a key with a new `<request-ulid>`, **then** deletes the old one, and again every 1.5 s. The new key comes first, so there is no moment without a request. A batch that lands sooner, as most do, writes one key.

### Staleness: each observer's own clock

A request whose publisher crashed must stop counting. Its age is **never** computed from a timestamp: comparing two hosts' wall clocks against a 2 s limit would ignore valid requests wherever the clocks differ by more than that.
- Each publisher remembers when it **first saw** each key, as a monotonic `Instant` (`first_seen_by_me`, in the branch's queue state). A key it has watched for **2 s** is stale, and ignored. A live requester rotates its key at 1.5 s, before any observer can expire it.
- The map holds only the keys of the latest listing, so it doesn't grow.
- **Cleanup:** an observer deletes a key it has watched for 10 s. That is safe, since a live requester has rotated many times by then. GC deletes what is left, by the usual grace period.
- **A new process** sees a crashed publisher's key as fresh for its own first 2 s. That costs it a few short waits, once.

### Checking: inside the batch's round

An attempt already stores its nodes and commits and runs the dirty check in one concurrent round (`try_join!` in `attempt`). It adds one more request to that round, a LIST of `_ledge/queue/<branch-hash>/`. With no race, the listing is empty and costs no latency, since it overlaps with writes the round makes anyway. The cost is one LIST request per batch.

### Yielding

If the listing shows a request from **another** publisher that isn't stale to this one, then after its compare-and-swap succeeds, the publisher:
1. answers its batch's members as usual (yielding never delays a merge that already landed);
2. drops its cached head, so its next batch reads the branch;
3. waits until the branch's head moves away from the one it published, or until **500 ms** pass. It polls the branch every 20 ms; a branch read is the cheapest request on the store.

The requester, meanwhile, retries with a **short** backoff (0–15 ms) instead of the exponential one, since it expects the other publisher to yield.

### Measured (a prototype on the test above, not in this PR)

| Handles | Merges per handle | p50 | p99 |
| ---: | --- | --- | --- |
| 2 | 128 / 113 | 0.45 / 0.37 s | 2.07 / 2.49 s |
| 3 | 67 / 66 / 70 | 1.3–1.5 s | 2.1–2.2 s |

The prototype had no staleness or renewal, so these numbers don't cover them; the regression test will. Starvation is gone: every handle gets about the same share, and the worst p99 falls from 11.6 s to about 2.5 s. The total drops (241 merges against 268 for two handles) because yielding costs some batching. **Routing stays the right answer for replicas:** one publisher had 410 merges with a p99 of 1.18 s. Turn requests are the fallback where routing can't apply.

### Correctness

Turn requests change only **when** a publisher tries its compare-and-swap, never what it publishes. The queue's invariants (design 0019, "Serializable") are untouched:
- a request lost, stale, or never seen only means less fairness;
- a crashed requester costs a publisher at most 500 ms per batch, and only until its key is stale to that publisher (2 s);
- clocks don't matter: nothing compares two hosts' times;
- two publishers both requesting a turn both yield at most once per batch, so neither can block the other for long;
- the requester's short backoff ends after the batch lands or gives up (`MERGE_ATTEMPTS`). Under the old backoff it would have used the same attempts more slowly.

### Settings

None are exposed. The thresholds are constants with the values above (2 losses, 1.5 s renewal, 2 s staleness, 10 s cleanup, 500 ms wait, 20 ms poll, 0–15 ms backoff), named in `publish.rs`. A setting can be added if a deployment needs one.

### Observability

`QueueObserver` gains `turn_requested(repo, branch)` and `yielded(repo, branch, wait)`, with empty defaults so the trait change isn't breaking. The server counts them (`ledge_merge_turns_requested_total`, `ledge_merge_yield_seconds`). A rising request rate on a cluster means routing isn't working: check the peers.

### Tests

- **The starvation test, as a regression:** the table's setup (two and three handles on `SlowStore`, sustained merges), with an assertion that each handle's p99 stays under a bound (for example 4 s) and its share of merges above, say, a quarter. It is `#[ignore]`d in CI like the sustained-merges test of design 0019, and run by hand in release mode across seeds.
- **Deterministic:** with the pausing test store, a publisher that loses twice writes its request. The winner's next batch lists it, the winner yields, and the requester's batch lands next. A crashed requester (a request with no publisher behind it) delays the winner's batches for at most 2 s in all, and its key is deleted after 10 s.
- **Renewal:** a batch held back for longer than 2 s keeps its turn request alive (the key rotates at 1.5 s, the new key before the old one is deleted), and an observer still yields to it.
- **Clock skew:** two handles whose wall clocks differ by a minute take turns as usual.
- **Requests:** a check is exactly one LIST and no GET.
- **No race, no cost:** with one publisher, no request is ever written, and its batches cost one extra LIST each.

## As built

Building it showed two flaws in "Yielding" above, both in the regression test (20 s of continuous merges, 16 workers per process, `SlowStore`):

1. **500 ms was too short.** A requester with a batch of 16 merges needed about 590 ms for one attempt, so it lost by a hair again and again: equal shares, but a p99 of 6.2 s for two processes.
2. **"Until the branch moves" let three publishers starve one.** Two of them saw the third's request and yielded, but each one's wait ended when the *other* published. The third got 16 of 576 merges in some runs.

So a publisher that yields **waits until the requests it saw are gone**, which is when their batches have landed, **for at most 2 s**. It lists the requests every 30 ms instead of reading the branch. The worst case hasn't changed: a crashed requester costs 2 s in all, after which its key is stale.

| Processes | Merges each | Smallest share of an equal one | p99 (worst of 40 runs) |
| ---: | --- | ---: | ---: |
| 2, without turns | 640 / 16 | 5% | 23.4 s |
| 2 | 272 to 304 | 94% | 2.9 s |
| 3 | 144 to 208 | 79% | 5.2 s |

Smaller differences:
- **The short backoff** (0 to 10 ms) lasts for 16 attempts after asking. Then the usual backoff returns. Otherwise a racer that never yields, such as plain commits, could use up all 64 attempts within a second or two.
- **A task renews the request**, not the retry loop, so it also stays fresh during a slow attempt. It deletes the request when the batch is done, also after a panic.
- **An error while listing or writing requests is ignored:** it costs fairness, never a merge.
- **The regression test runs in CI.** Its clock is simulated, so 20 s of merging take about a second.
- **GC doesn't delete old requests yet.** Any publisher of the branch does, after 10 s. What stays behind is one empty object per crash on a branch nobody merges into again.

## Alternatives considered

- **A lease per branch** (a lock object, acquired with compare-and-swap, renewed every batch). It makes publishers take turns by construction, but it costs a write per batch even without contention, and a holder that crashes stalls the branch until the lease expires.
- **Shorter backoff, or the winner pausing, alone.** Both measured above: neither is fair.
- **Forwarding between processes without a server.** That is routing (design 0019). Embedded processes have no address to forward to.
- **Doing nothing, and documenting "use routing".** The documentation should say it anyway. But a rollout would still starve some merges for seconds, and embedded multi-process users have no way out.

## Decisions (Gian, 2026-12-25, #379)

1. **About 10% less throughput is accepted** in exchange for fairness.
2. **Turn requests are also on in `ledge-server` with routing on.** They only matter while peer sets disagree.
3. **The request is in the key, and staleness is on each observer's monotonic clock.** No bodies, no wall clocks.
4. **One key per batch,** rotated only while the same batch is still retrying after 1.5 s, just before the 2 s expiry.

## Sources

No lakeFS material is involved. Inputs:

| Source | Accessed | What it informed |
| --- | --- | --- |
| `docs/verification/2026-12-25-merge-queue-two-replicas.md` (#369), issue #368 | 2026-12-25 | The starvation through the server |
| A probe on `SlowStore` (the table's setup), and a prototype of the yield, run locally and not committed | 2026-12-25 | The measurements above |
| Design 0019, ADR 0010, `crates/ledge-rs-core/src/repo/{publish,queue}.rs` | 2026-12-25 | The publisher's cycle, the cached head, what `_ledge/` operational prefixes may hold |

- [x] I did not consult lakeFS source code (any version) for this design.
