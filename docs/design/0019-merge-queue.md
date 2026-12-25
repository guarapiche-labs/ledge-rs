# Merge queue: many merges into one branch, each its own commit, few compare-and-swaps

- **Status:** Accepted (PR #323). Implementation: the slow test store and the targets (#324), `TreeBatch` (#327), the queue in core (#334), the load test (#336), the client's retry of a refused merge (#339), server flags, metrics and chart (#337) and routing (#340)
- **Date:** 2026-12-24
- **Crates:** `ledge-rs-core` (`Trees`, `merge`, a new `repo/queue.rs`, errors), `ledge-rs-server` (configuration, metrics, routing between replicas), `ledge-rs-client` (retries; the load test's burst scenario), `deploy/helm/ledge` (values, a headless Service)
- **Issue:** #135 (F6 of the distributed-systems review). Targets: #264, question 4 (Gian, 2026-12-24). Decisions on this note: PR #323 (Gian, 2026-12-24). Builds on #267 (idempotency keys) for clients that time out.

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
- **Later:** 100 merges/s per branch. Routing each branch to one replica (see "Several replicas") is part of this design, so that target needs no further structural change. Beyond that, the metadata store (#274).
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

The queue is **on everywhere**, embedded use included (Gian, PR #323):
- **The CLI** runs one merge per process. The queue is empty, so the merge publishes at once. The only cost is spawning the publisher task.
- **Python threads** that share one `Repository` (or `Catalog`) share its queue, and their merges batch together. Separate `Repository(...)` objects or processes each have their own queue and race on the CAS, like replicas: correct, with less batching.
- **CLI or Python against a server URL** use the server's queue.

**Waiting is invisible to callers**, as today's CAS retries are: the call takes longer, and returns the same result or error as a merge without a queue. When the 30 s wait runs out, the error is `concurrent-update`, which already means nothing changed. There's no Python API for the queue. The core logs at `debug` when a merge waits behind others (`queued behind N`), and Rust embedders can install a `QueueObserver` (see "Observability").

The **publisher is a spawned task** (`tokio::spawn`), not one of the waiting requests. A request that is cancelled (the client disconnects and axum drops the handler future) therefore can't take a batch down with it. The task exits when its queue is empty. Each queued merge waits on a `oneshot` channel for its result. If the publisher panics, the channels close, and every waiter fails with `storage-error`, which promises nothing: the panic may have come after the CAS (see "Failures").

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
Before this design, `Trees::apply` wrote each node as it built it. That was one round trip per tree level (leaves concurrently, then each inner level), and `write` skips nodes already in the cache. Chaining `k` applies that way costs `k × depth` serial round trips, which would defeat the batch.

`Trees` gets a **write overlay** for one batch:
- `apply_deferred` builds nodes into a batch-local map (id → node) instead of writing them;
- reads check the overlay, then the cache, then the store, so `apply` on `T₁` sees `T₁`'s new nodes;
- `flush()` writes every overlay node concurrently (`put_if_absent`, as today), then moves the nodes into the shared cache.

The overlay is not the cache: the byte-bounded cache may evict, and nothing in the overlay may be lost before the flush. Its size is bounded by the batch limits.

The overlay is useful outside the queue too. Since #328, `Trees::apply` itself builds in a batch and flushes it, so a lone `commit`, `commit_changes`, `merge` or `revert` stores its tree in one round instead of `depth` rounds. It also loads the leaves it changes in one concurrent round.

### Failures
| What fails | Effect |
| --- | --- |
| A merge conflicts in step 2 | only that merge fails, with `merge-conflict`; the chain continues without it |
| A storage error in step 1 or 3 (before the CAS) | nothing is published. The batch retries, then **every** merge in it fails with that error's kind (`storage-error`), not only the first (#370). Clients can retry: the branch didn't move |
| **Ambiguous CAS** (the put timed out or the connection dropped, so the store may or may not have applied it) | re-read the branch. If the head is `cₖ`, or has `cₖ` in its history, the CAS won. Otherwise treat it as lost and retry. If the re-read fails too, the next attempt looks again before building anything, so a batch that landed is reported as a success, not as `nothing-to-merge` (#370). If no attempt can tell, every merge fails with `storage-error` (outcome unknown). A head found **past** `cₖ` holds other writers' commits, so a batch with a collected source (design 0016) is never moved back from there; its collected sources still fail. A put that stalls and lands later (#270, F10) makes the retry's CAS fail. The retry re-reads the branch, finds `cₖ` in its history, and reports success instead of publishing the batch twice |
| The publisher panics or the process stops | waiting merges fail (`storage-error`, never `concurrent-update`, or the connection is gone). A batch whose CAS already succeeded is on the branch, and its clients don't know: as for any lost response, #267 |
| `MERGE_ATTEMPTS` lost CASes | each merge in the batch fails with `concurrent-update` (every member, #370), nothing published |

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

**`ledge-rs-client` retries `concurrent-update` automatically**, twice, after its `Retry-After` with jitter, as it does for `429` (design 0014). That is safe without idempotency keys, because the server guarantees that nothing ran. The CLI and Python against a server get this through the client.

Once a merge is in a batch, its deadline no longer applies: it finishes, or fails with the batch.

### Clients that time out
A client that gives up while its merge waits:
- if the request was cancelled before a batch took it, the publisher skips it: nothing happens;
- if it was already in a batch, it lands, and the client doesn't know.

The second case is F3's: an idempotency key (#267) lets the retry return the original commit. Until then, it is documented as today: a retried merge that already landed returns `nothing-to-merge`, and that means success (`docs/consistency.md`).

### Several replicas: route each branch to one replica
The queue serializes merges **within** a process. Without routing, `n` replicas behind a load balancer run `n` publishers that race on the CAS. That's still far fewer contenders than today's one per request, and each lost CAS costs only a cheap rebase. But batches are `n` times smaller, and the CAS losses come back. So **the replicas route merges among themselves**: each `(repo, dest)` has one **owner** replica, and the others forward its merges to it. Then one publisher per branch batches every merge into it, whatever replica the request reached. That is what makes 100/s reachable.

**Why in the server, not the ingress.** An ingress can't do it portably:
- Ingress paths can't match `/repos/*/branches/*/merge` without controller-specific regular expressions.
- Hashing on a path is controller-specific (ingress-nginx annotations, and ingress-nginx is retired: no releases since March 2026). Gateway API has no standard consistent hashing.
- In-cluster clients (Dagster or rivers pods) usually call the Service directly and never pass the ingress.

Routing inside ledge works with any ingress, and for in-cluster clients.

**Membership.**
- The chart adds a **headless Service** (`<release>-peers`, `clusterIP: None`, ready pods only) over the same pods.
- Each replica resolves its DNS name every 5 s (`--peers <dns name>`, `LEDGE_PEERS`) to get the peer set. It knows its own address from `POD_IP` (the downward API).
- No Kubernetes API access, no new RBAC, no coordination service.

**Ownership.** The owner of `(repo, dest)` is chosen by **rendezvous hashing**: the peer with the highest `BLAKE3(repo, dest, peer address)`. Every replica computes it alone from its own peer set. When a replica joins or leaves, only the branches it owns (about `1/n`) change owner.

**Forwarding.** This applies to the merge route (`POST /api/v1/repos/{repo}/branches/{dest}/merge`) and nothing else. Reads stay load-balanced.
- A replica that isn't the owner forwards the **raw request**, before authenticating it: method, path, body (merge bodies are small and within design 0014's limits) and headers, including `Authorization`. It adds `X-Forwarded-For` and a hop marker, `Ledge-Forwarded: 1`. It relays the owner's response as it is.
- **The owner authenticates and authorizes the request itself**, as if it had come directly. No replica trusts another's view of the principal, so routing adds no new trust between replicas, and needs no shared secret. The cost is a second credential check. API keys are cached after their Argon2 check (design 0014), and an OIDC token is a signature check.
- **A request carrying the hop marker is never forwarded again**, so disagreeing peer sets can't loop. A client that sets the marker itself only opts out of routing: its merge is still correct, just not batched with the others.
- **The owner trusts `X-Forwarded-For` from its peers** (addresses in its peer set) in addition to `audit.trustedProxies`. Audit records and failed-login limits then see the real client.
- **The owner is unreachable** (connection refused, or no connection within 1 s): the replica handles the merge itself. That is correct (the CAS), just not batched, and it is counted in a metric.
- **The connection fails after the request was sent:** the merge may have landed. The replica answers `502 storage-error`, which promises nothing, never `concurrent-update`, which promises that nothing ran. This is the lost-response case of #267.
- The forwarding timeout is `merge_queue.max_wait` + 10 s, so the owner's own deadline answers first.

**Safety.** Routing is an optimization, never a correctness requirement. While peer sets disagree (a rollout, a scale-up), two replicas can both think they own a branch. Their publishers then race on the CAS as without routing, and all the queue's invariants still hold.

**Security.** Forwarding sends the caller's credentials from one ledge pod to another, inside the cluster, to addresses from the release's own headless Service. Those are the same credentials, on the same network path, that the ingress or Service already uses to reach the pods. Where traffic inside the cluster must be encrypted, that's the service mesh's job, as it is today. **Replicas don't trust each other** (Gian, PR #323): the owner always checks the forwarded credential itself, and never accepts a principal named by another replica. Forwarding is never a way around authentication or authorization.

**Off by default outside the chart.** Without `--peers`, a server never forwards. The chart sets `--peers` whenever `replicaCount > 1` or the HPA is on (`routing.enabled`, default `true`).

### What goes through the queue
- **`merge`:** always.
- **`commit_changes`:** not in this design. Its interface is still open until the delta-rs integration starts (#271, with #266 and design 0017), so it joins the queue then, in its own change (Gian, PR #323). The shape is known: its expected-head check becomes the batch's per-path conflict check against the running head; `Exact(E)` passes only if `Rᵢ == E`; and it has no source, so there's no retirement check.
- **`commit` (staged), `reset`, `reset_hard`, `revert`:** stay outside. They keep racing the CAS, which stays correct: the publisher's CAS loses, and its batch rebases. They are rare on a merge target, and `main` is protected by default.

### Observability
Core reports to an optional `QueueObserver` (in `RepoOptions`, like `RefObserver`), and the server implements it with `metrics`:
- `ledge_merge_queue_waiting{repo}` (gauge);
- `ledge_merge_batch_size{repo}` (histogram, merges per CAS);
- `ledge_merge_queue_wait_seconds{repo}` (histogram, queued → published);
- `ledge_ref_cas_retries_total{repo,op}`, the metric the issue asked for, also counted for `commit`, `commit_changes` and `reset`;
- `ledge_merge_queue_rejected_total{repo,reason}` with `full`, `paths` or `deadline`;
- `ledge_merge_forwarded_total{result}` with `forwarded`, `owner-unreachable` or `failed-after-send`, and `ledge_peers` (a gauge: the size of the peer set).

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
- **Client:** `concurrent-update` is retried twice after `Retry-After`, then returned.
- **Routing:**
  - rendezvous ownership is stable, and moves only the leaving peer's branches;
  - three in-process servers with a static peer list: merges sent to any of them for one branch publish on its owner;
  - a forwarded request is authenticated by the owner (a bad key fails there), and is never forwarded twice;
  - an unreachable owner leads to local handling;
  - a failure after sending gives `502`, not `503`;
  - `X-Forwarded-For` is trusted from peers only.
- **The kind e2e:** two replicas with routing on; a burst of merges through the Service all succeed, and the forwarding metric is non-zero.
- **The load test (#63):** a `burst` scenario in `crates/ledge-rs-client/examples/loadtest.rs`. N runs prepare their branches, wait at a barrier, then all merge into `main` at once; it reports per-merge latency and failures. It runs on local disk and on RustFS, and the results go in `docs/verification/`. **S3 costs money: ask Gian before running it there.**

## Implementation plan (after review)
Two waves. The core changes are sequential (one crate); the rest fan out.

1. **Wave 1:**
   - **PR 1:** `Trees` deferred-write overlay (`apply_deferred`, `flush`), with tests. Not yet used by `merge`.
   - **PR 2:** the test slow store, and the burst and replica tests as they stand on `main` (marked `#[ignore]` until PR 3), to record the baseline.
2. **Wave 2:**
   - **PR 3:** `repo/queue.rs`; `merge` split into prepare and publish; the limits in `RepoOptions`; `QueueObserver`.
   - **PR 4:** server flags, metrics, chart values and schema, the dashboard and alert, and the client's `concurrent-update` retries. Docs:
     - `docs/consistency.md`: the throughput limit, with the burst numbers;
     - `docs/deploying.md`: sizing;
     - `docs/errors.md`: `concurrent-update`'s new causes.
   - **PR 5:** the load test's `burst` scenario and a verification note.
3. **Wave 3:**
   - **PR 6:** routing between replicas (the server's peer set, ownership, forwarding, and trusting `X-Forwarded-For` from peers), with the chart's headless Service, `routing.*` values and schema, the kind e2e case, and `docs/deploying.md`. It is a server and chart change only, independent of the core, so it can start once PR 4 has settled the flags.
   - **Later:** `commit_changes` through the queue, when the delta-rs work (#271) starts.

## Decisions (Gian, PR #323, 2026-12-24)
1. **Rejections are `concurrent-update`** (503 + `Retry-After`), and `ledge-rs-client` retries them automatically, twice.
2. **The defaults** stand: 256 waiting merges and 1M waiting paths per branch, a 30 s wait, and batches of 32 merges or 100,000 paths.
3. **The queue is on everywhere,** embedded included. Waiting is invisible to callers (see "Where the queue lives").
4. **`commit_changes` stays out** until the delta-rs integration starts.
5. **Routing each branch to one replica is part of this design.** It's done **in the server**, not at the ingress ("Several replicas").
6. **Replicas don't trust each other.** A replica forwards the caller's raw request, credentials included, and the owner checks the credentials again ("Security").

## Alternatives considered
- **A plain per-branch lock** around the whole merge (the experiment): fair, but about 25% slower, because everything is serialized. Rejected.
- **Batching into one combined merge commit** (several sources as parents of one commit): fewer commits, but merges lose their own message and author (F5). Rejected (#264).
- **Only tune the backoff:** it can't fix the cause, which is a wasted 7–9 round trips per lost CAS.
- **Lock only the publish step, without batching:** fair and cheaper than the lock, but one CAS per merge caps a branch at about 1 / (publish time): roughly 10–15/s on S3. Batching is what reaches 50/s.
- **A linger window** (wait a few milliseconds to grow batches): adds latency at low load. Natural batching already grows batches with the load.
- **The metadata store** (#274): the long-term answer for higher rates (v0.4). This design keeps the zero-dependency object-store mode.
- **Routing at the ingress** (hashing on the request path): rejected for the reasons in "Several replicas". Deployments can still do it as well; it only makes forwarding rare.
- **Forwarding an authenticated principal** between replicas (one check, plus a shared secret or mTLS between pods): it saves the owner's credential check, but adds a trust relationship between replicas and a secret to manage. Re-authenticating is simpler and adds no new trust.
- **A leader per branch through leases on the object store:** it needs clocks or lease renewals in storage, and that is the coordination problem the metadata store (#274) solves properly.

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| <https://kubernetes.io/blog/2025/11/11/ingress-nginx-retirement/> | 2026-12-24 | ingress-nginx gets no releases after March 2026, so path hashing through its annotations isn't a basis for the chart |

Otherwise, this design follows:
- the distributed-systems review (F6, private);
- the decisions on #264;
- the local load test (`docs/verification/2026-12-19-load-test-local.md`) and the lock experiment on #135;
- ledge's own merge, commit and GC protocols (designs 0001 and 0016).

Group commit is a general database technique.

- [x] I did not consult lakeFS source code (any version) for this design.
