# Merge queue: many merges into one branch, each its own commit, few compare-and-swaps

- **Status:** Draft, for review
- **Date:** 2026-12-24
- **Crates:** `ledge-rs-core` (`Trees`, `merge`, a new `repo/queue.rs`, errors), `ledge-rs-server` (configuration, metrics), `deploy/helm/ledge` (values), `ledge-rs-client` (the load test's burst scenario)
- **Issue:** #135 (F6 of the distributed-systems review). Targets: #264, question 4 (Gian, 2026-12-24). Builds on #267 (idempotency keys) for clients that time out.

## Problem

Every merge into a branch publishes with one compare-and-swap (CAS) on the branch ref. When the CAS loses, the merge waits a jittered backoff, then recomputes against the new head (design 0001, "Merge"). With many merges into one branch at once:

| Concurrent runs (local disk, #63) | Runs/s | p50 | p99 | `503 concurrent-update` |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 28 | 38 ms | 73 ms | 0 |
| 8 | 75 | 38 ms | 1.7 s | 0 |
| 32 | 83 | 40 ms | 7.6 s | 1 |
| 64 | 85 | 44 ms | 11.0 s | 2 |

On RustFS with data on disk, 64 runs had a p50 of 22 s. The review estimates about 10 merges/s per branch on S3.

**Why.** One merge attempt is a chain of dependent storage round trips:
1. read the branch;
2. list its staging token (the dirty check);
3. compute the merge base and the two diffs (mostly cached);
4. apply the changes to the tree, one round of node writes per tree level (3–4 on a large tree);
5. write the commit;
6. compare-and-swap the ref;
7. re-check that the source wasn't collected (design 0016).

That is 7–9 round trips, 150–300 ms on S3. Any other merge that lands in that window wastes the whole attempt. Losers back off, and some lose again and again: throughput stays flat, the tail grows without bound, and a few merges run out of attempts.

**The per-branch lock experiment** (#135, branch `exp/branch-locks`) held an in-process lock for the whole merge. p99 dropped 4–6×, but throughput fell about 25%, because all 7–9 round trips of every merge were then serialized. The lesson: **serialize only the publish step, and amortize it over many merges.**

### Targets (Gian, #264 Q4)
- **v0.2 (this design):**
  - a **burst of 50 concurrent merges** into one branch all succeed, with **p99 under 2 s on S3**;
  - **at least 50 merges/s sustained** per branch.
- **Later:** 100 merges/s per branch, likely with each branch routed to one replica (see "Several replicas"). Beyond that, the metadata store (#274).
- **One commit per merge, chained:** each merge keeps its own message, author, committer and metadata (F5, #268). No combining.

## Design

### Overview
A merge into branch `dest` runs in two phases:

1. **Prepare**, concurrently and outside any queue. Resolve the source, read the head, compute the merge base and the source's changes, check for conflicts against that head, and build the merged tree against it. All the expensive work happens here, in parallel across requests.
2. **Publish**, through a per-branch **queue** in the process. One **publisher** task per busy branch takes the queued merges in arrival order, in **batches**. For each batch it:
   - rebases every merge onto the running head, in memory;
   - chains them into one commit each (`H ← c₁ ← c₂ ← … ← cₖ`);
   - writes all their new tree nodes and commits in **one concurrent round**;
   - moves the branch from `H` to `cₖ` with **one CAS**.

Batches form on their own: while one batch publishes, new arrivals queue, and the next batch takes them all (up to the limits). Nothing waits for a batch to fill. An idle branch publishes a lone merge at once, with no added delay. The pattern is the group commit of databases.

### Where the queue lives
`Repository::Inner` gets a map `branch → BranchQueue`. The `Catalog` caches one `Repository` per repository, and the server's per-request handles (`repo_as`, `with_identity`) share its `Inner`. So **all requests in one process share one queue per branch**. Embedded use (CLI, Python) gets the same queue for its own threads.

A `BranchQueue` holds:
- the FIFO of prepared merges;
- whether a publisher task is running;
- the head the publisher last published, with its store version (see "Publish").

The map drops a branch's entry when its queue is empty and no publisher runs, so idle branches cost nothing.

The **publisher is a spawned task** (`tokio::spawn`), not one of the waiting requests. A request that is cancelled (the client disconnects and axum drops the handler future) therefore can't take a batch down with it. The task exits when its queue is empty. Each queued merge waits on a `oneshot` channel for its result. If the publisher panics, the channels close, and every waiter fails with an internal error. Nothing was published, unless the panic came after the CAS; see "Failures".

### Prepare (per merge, concurrent)
Exactly what `merge` does today up to the build, against the head `Hₚ` it reads:
- resolve `source`, run the retired check of design 0016 when it's a commit ID, and read `dest`'s state;
- refuse a dirty `dest` (`dirty-branch`);
- compute `base = merge_base(src, Hₚ)`, the source changes `Δ = diff(base, src)`, and `NothingToMerge` when `base == src`;
- **check for conflicts against `Hₚ`**, by the rules of `three_way`. A merge that already conflicts fails here, before queueing, so it never costs the queue anything;
- **build** `Tₚ = apply(tree(Hₚ), Δ')`, where `Δ'` is `Δ` resolved by the strategy. The new nodes are written normally, concurrently with other requests. Nodes are content-addressed, so unused ones are harmless garbage, as today after a lost CAS.

The prepared merge is queued with:
- `src` and `base`;
- `Δ`, with the source side's entries;
- `Hₚ` and `Tₚ`;
- the strategy, message and metadata;
- **the caller's identity** (committer, author, audit context): each commit and audit event carries its own requester, not the publisher's;
- a deadline (see "Limits").

### Publish (per batch, serialized per branch)
The publisher pops a batch: merges from the front, oldest first, up to `batch_max_merges` and `batch_max_paths`. A single merge larger than `batch_max_paths` forms a batch of its own.

It skips any waiter whose result channel is closed (its request was cancelled) or whose deadline has passed. The latter gets `concurrent-update`.

Then:

1. **Head.** `R` is the head and version it last published, if it has one. Otherwise it reads the branch. A stale `R` is harmless, because the CAS in step 4 fails, and the batch retries from a fresh read. This saves a read per batch while the publisher is the branch's only writer.
2. **Rebase each merge onto the running head,** in order. Start with `R`; after each merge, the running head is its new commit. For merge `i` with the running head `Rᵢ`:
   - **Base.** Recompute `merge_base(src, Rᵢ)`. It changes only if an earlier merge brought in more of this source's history (rare). If it changed, recompute `Δ` and the conflicts under the queue, as in Prepare. To make this walk work, the batch's own commits go into the commit cache as they are built; they are immutable and content-addressed, so that's safe.
   - **Conflicts.** Only paths changed between `Hₚ` and `Rᵢ` can create a new conflict, since `Δ` was checked against `Hₚ`. Let `D = diff(tree(Hₚ), tree(Rᵢ))`; `D` is empty when `Rᵢ == Hₚ`. For each path in both `D` and `Δ`, apply the three-way rule against `Rᵢ`. On a conflict (strategy `fail`), that merge fails with `merge-conflict` and is dropped from the batch. The chain continues without it.
   - **Build, by the smaller side.** Prolly trees are history-independent (design 0001): the same entries always give the same tree, in whatever order they were applied. So the merged tree is either:
     - `apply(tree(Rᵢ), Δ')`, or
     - `apply(Tₚ, D')`, where `D'` is `D` minus the paths the merge decides, plus the strategy's choice for those it shares.

     The publisher computes whichever touches fewer paths. A large merge prepared against a recent head costs only the few changes since. A small merge behind a large one costs only its own paths. That is how **a large merge doesn't hold up small ones.**
   - **Commit.** Build `cᵢ` in memory: `parents = [Rᵢ, src]`, `generation = max(gen(Rᵢ), gen(src)) + 1`, and the caller's message, metadata, committer and author. It is signed, if the repository signs (ADR 0009). It is the same commit a lone merge would create; only the time and the parent differ.
   - **Already merged.** If the recomputed base is `src` itself (`src` is already an ancestor of `Rᵢ`), the merge fails with `nothing-to-merge`, as today. A second merge of the same source in one batch hits this.
3. **Write, in one round.** All the batch's new nodes (from step 2's applies, held in a **deferred-write overlay**, below) and all its commits are written concurrently, bounded by the store concurrency. The dirty check (a list of `dest`'s staging token) runs in the same round. A dirty `dest` fails the whole batch with `dirty-branch`: every merge in it would fail that way alone.
4. **CAS** the branch from `R` to `cₖ` (incrementing `seq` once; staging and sealed unchanged).
   - **It wins:** go to step 5.
   - **It loses** (another process moved the branch): re-read the branch and redo steps 2–4 for the same batch, with the jittered backoff and `MERGE_ATTEMPTS` as today. Losing is cheap to redo: the prepared trees stay valid, and the rebase costs the few changes since.
5. **Re-check retirements** (design 0016): one `HEAD` per merge, concurrently. If any source was collected, back the whole batch out with today's `undo_branch_move` (CAS `cₖ → R`). Those merges fail with `commit-collected`. The others go back to the **front** of the queue, in order, and publish in the next batch. This keeps design 0016's rule that a branch never stays on a commit whose data is gone, and its one narrow window, unchanged. The next batch starts only after this step, so a back-out can't race the publisher's own next CAS.
6. **Report.** Each merge gets its own `cᵢ`. Then the publisher emits one audit event per merge, in chain order: `merge` on `branch:<dest>`, `before = Rᵢ`, `after = cᵢ`, with the caller's identity and context. `before`/`after` form an unbroken chain from `R` to `cₖ`, as if the merges had landed one by one. Like today, events are emitted only after step 5 passes.

The audit events and the returned IDs are the same as for sequential merges. **The only visible difference:** `c₁ … cₖ₋₁` were never the branch head by themselves. A reader goes from `R` straight to `cₖ`, as if it had polled less often.

### Deferred node writes (`Trees`)
Today `Trees::apply` writes each node as it builds it. That is one round trip per tree level (leaves concurrently, then each inner level), and `write` skips nodes already in the cache. Chaining `k` applies that way costs `k × depth` serial round trips, which would defeat the batch.

`Trees` gets a **write overlay** for one batch:
- `apply_deferred` builds nodes into a batch-local map (id → node) instead of writing them;
- reads check the overlay, then the cache, then the store, so `apply` on `T₁` sees `T₁`'s new nodes;
- `flush()` writes every overlay node concurrently (`put_if_absent`, as today), then moves the nodes into the shared cache.

The overlay is not the cache: the byte-bounded cache may evict, and nothing in the overlay may be lost before the flush. Its size is bounded by the batch limits.

The overlay is useful outside the queue too: a lone `commit` or `commit_changes` could flush its tree in one round instead of `depth` rounds. That is not part of this design, and has its own issue.

### Failures
| What fails | Effect |
| --- | --- |
| A merge conflicts in step 2 | only that merge fails, with `merge-conflict`; the chain continues without it |
| A storage error in step 1 or 3 (before the CAS) | nothing is published. The batch retries up to 3 times, then each merge in it fails with that error (`storage-error`). Clients can retry: the branch didn't move |
| **Ambiguous CAS** (the put timed out or the connection dropped, so the store may or may not have applied it) | re-read the branch. If the head is `cₖ`, or has `cₖ` in its history, the CAS won. Otherwise treat it as lost and retry. A put that stalls and lands later (#270, F10) makes the retry's CAS fail. The retry re-reads the branch, finds `cₖ` in its history, and reports success instead of publishing the batch twice |
| The publisher panics or the process stops | waiting merges fail (internal error, or the connection is gone). A batch whose CAS already succeeded is on the branch, and its clients don't know: as for any lost response, #267 |
| `MERGE_ATTEMPTS` lost CASes | each merge in the batch fails with `concurrent-update`, nothing published |

### Limits
Every limit has a server flag and a chart value, with these proposed defaults:

| Setting | Default | Effect when exceeded |
| --- | ---: | --- |
| `merge_queue.max_waiting` per branch | 256 | the merge is refused before queueing: `concurrent-update` (503 + `Retry-After`), nothing changed |
| `merge_queue.max_waiting_paths` per branch (sum of queued `Δ`s) | 1,000,000 | refused, likewise. This bounds the queue's memory: a queued path costs about 200 bytes, so about 200 MB per branch at the limit. A merge larger than the limit is admitted alone into an empty queue |
| `merge_queue.max_wait` | 30 s | a merge not yet in a batch by then fails with `concurrent-update`. This is below the usual 60 s proxy timeout, so the client sees the answer rather than a gateway error |
| `merge_queue.batch_max_merges` | 32 | the rest wait for the next batch |
| `merge_queue.batch_max_paths` | 100,000 | the rest wait. A larger lone merge forms its own batch |

`concurrent-update` already means "the branch was too busy; nothing changed; retry after `Retry-After`" (`docs/errors.md`), so callers need no new handling. The metrics tell the causes apart.

Once a merge is in a batch, its deadline no longer applies: it finishes, or fails with the batch.

### Clients that time out
A client that gives up while its merge waits:
- if the request was cancelled before a batch took it, the publisher skips it: nothing happens;
- if it was already in a batch, it lands, and the client doesn't know.

The second case is F3's: an idempotency key (#267) lets the retry return the original commit. Until then, it is documented as today: a retried merge that already landed returns `nothing-to-merge`, and that means success (`docs/consistency.md`).

### Several replicas
The queue serializes merges **within** a process. With `n` replicas behind a load balancer, `n` publishers still race on the CAS. That's far fewer contenders than today's one per request, and each lost CAS costs only a cheap rebase, not a full re-merge. Fairness across replicas still comes from backoff.

The later target of 100/s needs each branch's merges to reach one replica. An ingress can hash on the request path (`/api/v1/repos/{repo}/branches/{dest}/merge`). That is a chart option for a follow-up issue, not part of this design.

### What goes through the queue
- **`merge`:** always.
- **`commit_changes`:** joins the queue once #266 (design 0017) lands. Its expected-head check is the batch's per-path conflict check, run against the running head: `Paths(E)` compares its paths between `E` and `Rᵢ`, and `Exact(E)` passes only if `Rᵢ == E`. It has no source, so no retirement check. This follows the decisions on #266.
- **`commit` (staged), `reset`, `reset_hard`, `revert`:** stay outside. They keep racing the CAS, which stays correct: the publisher's CAS loses, and its batch rebases. They are rare on a merge target, and `main` is protected by default.

### Observability
Core reports to an optional `QueueObserver` (in `RepoOptions`, like `RefObserver`), and the server implements it with `metrics`:
- `ledge_merge_queue_waiting{repo}` (gauge);
- `ledge_merge_batch_size{repo}` (histogram, merges per CAS);
- `ledge_merge_queue_wait_seconds{repo}` (histogram, queued → published);
- `ledge_ref_cas_retries_total{repo,op}`, the metric the issue asked for, also counted for `commit`, `commit_changes` and `reset`;
- `ledge_merge_queue_rejected_total{repo,reason}` with `full`, `paths` or `deadline`.

There is no branch label, to keep cardinality low, as in design 0018. The Grafana dashboard gets a panel, and the `PrometheusRule` an informational alert on rejections.

### Invariants
- **Serializable:** the result of a batch is the result of running its merges one after another, in queue order, against the branch, each with its own conflict check. No merge is applied against a head it wasn't checked against.
- **One commit per merge,** carrying its caller's message, metadata and identity. History is a first-parent chain `R ← c₁ ← … ← cₖ`.
- **Atomic per batch:** readers see `R` or `cₖ`, never a partly written batch. Nodes and commits are written before the CAS.
- **A conflict, a collected source, a cancellation or a deadline fails only that merge.** Only a dirty branch, a storage error, or running out of attempts fails the whole batch.
- **Design 0016 holds:** no branch stays on a commit whose data was deleted, with the same narrow window.
- **No storage format change:** merge commits are ordinary commits (`FORMAT = 1`). Nothing about the queue is stored.
- **Bounded memory:** the per-branch limits on queued merges and paths, and the per-batch path limit for the overlay.

## Tests
- **A slow store for tests:** an `InMemory` wrapper that adds a fixed latency per operation (S3-like: 15 ms reads, 30 ms writes), and can fail or stall a chosen put. The 50-merge target is then checkable in CI without spending money.
- **The burst (core):** 50 branches, each with its own changes, then 50 concurrent merges into `main` on the slow store. All succeed, and p99 is under 2 s. `main`'s first-parent history has exactly 50 new merge commits, each with its own message and author. This fails on `main` today, which has a p99 of seconds and some `concurrent-update`. Repeat across seeds, in debug and in release.
- **Sustained:** merges arriving at 50/s for 20 s on the slow store. None is rejected, and the queue wait stays bounded.
- **Equivalence (property test, across seeds):** random batches of merges, some conflicting and some with overlapping paths under each strategy. The final tree and the set of failures equal sequential application in queue order.
- **Smaller side:** a large merge prepared against `Hₚ`, with small merges landing first. The result is identical whichever way it's built, and the large merge's publish touches only the small changes, which the overlay counts can check.
- **Isolation:**
  - one conflicting merge in a batch fails alone;
  - a collected source backs out the batch, fails only its own merge, and the others land next batch;
  - a duplicate source gives `nothing-to-merge` for the second;
  - a dirty `dest` fails the batch.
- **Limits and cancellation:**
  - a full queue and the path limit refuse with `concurrent-update`, nothing changed;
  - an expired deadline: not published;
  - a request dropped while queued: not published;
  - a request dropped after its batch started: published.
- **Ambiguous CAS:** the slow store applies a put but returns an error. The batch reports success after re-reading.
- **Several replicas:** two `Repository` handles opened separately (two queues) on one store, 50 merges split between them. All succeed; across seeds, debug and release.
- **Audit:** `k` `merge` events with each caller's context, chained `before → after`; none for a backed-out batch.
- **Server:** the flags, the metrics, and `concurrent-update` with `Retry-After` on rejection.
- **The load test (#63):** a `burst` scenario in `crates/ledge-rs-client/examples/loadtest.rs`. N runs prepare their branches, wait at a barrier, then all merge into `main` at once; it reports per-merge latency and failures. It runs on local disk and on RustFS, and the results go in `docs/verification/`. **S3 costs money: ask Gian before running it there.**

## Implementation plan (after review)
Two waves. The core changes are sequential (one crate); the rest fan out.

1. **Wave 1:**
   - **PR 1:** `Trees` deferred-write overlay (`apply_deferred`, `flush`), with tests. Not yet used by `merge`.
   - **PR 2:** the test slow store, and the burst and replica tests as they stand on `main` (marked `#[ignore]` until PR 3), to record the baseline.
2. **Wave 2:**
   - **PR 3:** `repo/queue.rs`; `merge` split into prepare and publish; the limits in `RepoOptions`; `QueueObserver`.
   - **PR 4:** server flags, metrics, chart values and schema, the dashboard and alert. Docs:
     - `docs/consistency.md`: the throughput limit, with the burst numbers;
     - `docs/deploying.md`: sizing;
     - `docs/errors.md`: `concurrent-update`'s new causes.
   - **PR 5:** the load test's `burst` scenario and a verification note.
   - **Later:** `commit_changes` through the queue, after #266.

## Open questions (for review)
1. **Rejections as `concurrent-update`** (503 + `Retry-After`; proposed, no new error), or a new `queue-full` type? Should `ledge-rs-client` retry them automatically like `429`? It's safe, since nothing ran (proposed: yes, twice).
2. **The defaults:** 256 waiting merges and 1M waiting paths per branch, 30 s wait, and batches of 32 merges or 100,000 paths. Reasonable?
3. **Queue on by default everywhere**, embedded included (proposed), or only in the server?
4. **`commit_changes` in the queue** after #266 (proposed), or only merges for v0.2?
5. **Per-branch routing** at the ingress, for 100/s: a follow-up issue (proposed), or part of this?

## Alternatives considered
- **A plain per-branch lock** around the whole merge (the experiment): fair, but about 25% slower, because everything is serialized. Rejected.
- **Batching into one combined merge commit** (several sources as parents of one commit): fewer commits, but merges lose their own message and author (F5). Rejected (#264).
- **Only tune the backoff:** it can't fix the cause, which is a wasted 7–9 round trips per lost CAS.
- **Lock only the publish step, without batching:** fair and cheaper than the lock, but one CAS per merge caps a branch at about 1 / (publish time): roughly 10–15/s on S3. Batching is what reaches 50/s.
- **A linger window** (wait a few milliseconds to grow batches): adds latency at low load. Natural batching already grows batches with the load.
- **The metadata store** (#274): the long-term answer for higher rates (v0.4). This design keeps the zero-dependency object-store mode.

## Sources

No external sources. This design follows:
- the distributed-systems review (F6, private);
- the decisions on #264;
- the local load test (`docs/verification/2026-12-19-load-test-local.md`) and the lock experiment on #135;
- ledge's own merge, commit and GC protocols (designs 0001 and 0016).

Group commit is a general database technique.

- [x] I did not consult lakeFS source code (any version) for this design.
