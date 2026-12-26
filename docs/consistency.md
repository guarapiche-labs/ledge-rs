# Consistency guarantees and limits

What ledge-rs guarantees when several writers work on the same repository at once, and what it doesn't guarantee yet. It applies the same way to an embedded `Repository` and to `ledge-server`, which adds authentication and roles but not different semantics. Each limit links to the issue that tracks it; most were found in a distributed-systems review of the design in December 2026.

## What holds

- **Atomic branch updates.** A branch is one small record, replaced by a conditional write (compare-and-swap) on the object store. A commit, merge, reset or branch creation either lands completely or not at all, and readers see the old state or the new one, never a mix.
- **Contention is serialized, not lost.** When two commits or merges race on one branch, the one that loses the conditional write re-reads the branch and rebuilds on the new head, with backoff. If the branch keeps moving, the call eventually gives up with [`concurrent-update`](errors.md#concurrent-update) (HTTP 503 with `Retry-After`), and nothing has changed.
- **No split brain, no stale writers.** There is no leader to fail over. A writer working from an outdated branch state is rejected by the conditional write, and a sequence number on every update means an old state can't be mistaken for the current one (no ABA).
- **Immutable history.** Commits and tree nodes are content-addressed and never rewritten, so a commit ID names the same content for as long as its data exists (see [garbage collection](#garbage-collection-and-old-commit-ids)).
- **Merges detect write-write conflicts.** A three-way merge compares whole paths. If both sides changed the same path differently, the merge fails with [`merge-conflict`](errors.md#merge-conflict) and lists the paths, unless you choose a `strategy`. A merge into a branch with uncommitted changes fails with [`dirty-branch`](errors.md#dirty-branch).
- **The client's automatic retries are safe.** The Rust client (and so Python and the CLI) retries only HTTP 429 (up to three times) and HTTP 503 [`concurrent-update`](errors.md#concurrent-update) (up to twice). The server returns both only when nothing ran or changed. It never resends streamed uploads.

## Limits today

### `commit_changes` is last-writer-wins per path

`commit_changes` (the batch path that commits without staging) applies its changes to whatever the branch head is at that moment. If two writers change the same path at the same time, both calls succeed, and the later one's version is what the branch keeps. The earlier version is still in history, but nobody is told.

**What to do:** give each pipeline run its own branch and merge it. A merge *does* detect that both sides changed the same path. An optional "expected head" check is planned: [#266](https://github.com/guarapiche-labs/ledge-rs/issues/266).

### Retrying after a timeout isn't idempotent

Writes, commits and merges carry no request ID. If a call times out, or its response is lost, you can't tell whether it landed. Retrying it can apply the change twice, or put back an old value over a newer one that another writer wrote in between.

**What to do:** after a timeout, read the branch head (and the path) before retrying, instead of retrying blindly. With a branch per run, repeating a merge that already landed returns [`nothing-to-merge`](errors.md#nothing-to-merge), so treat that as success. Idempotency keys are planned: [#267](https://github.com/guarapiche-labs/ledge-rs/issues/267).

### A stalled write can land twice

A write (`put`, `delete`) stages its change under the branch's current staging token, then re-reads the branch to check that the token is still current. If the writer stalls between the two, a commit can publish its change, and the writer, seeing a new token, stages it again. A newer write to the same path, committed in between, is then overwritten by the old value at the next commit: readers see old, new, old. The write was reported once, as a success. A deterministic test shows it ([`stalled_put.rs`](https://github.com/guarapiche-labs/ledge-rs/blob/main/crates/ledge-rs-core/tests/stalled_put.rs), #270). It needs a pause of the writer at that exact point, longer than two commits of the same path, so it is rare, but a slow or stalled client can cause it.

**What to do:** don't let two writers write the same path on one branch at the same time. A branch per writer avoids it, and so does `commit_changes`, which doesn't stage. The fix comes with idempotency keys ([#267](https://github.com/guarapiche-labs/ledge-rs/issues/267)), which let the retry recognise its own committed change.

### Merges don't detect stale reads

A merge knows which paths each side *wrote*, not which paths a job *read*. Two jobs where each reads what the other writes can both merge cleanly, giving a result that running them one after the other couldn't produce (write skew).

**What to do:** if a job's output depends on data another concurrent job changes, run them in sequence, or merge one before the other starts.

### Overlapping commits can be combined

Uncommitted changes belong to the branch, not to a writer. If two `commit` calls on one branch overlap, the later one can publish the earlier one's staged changes together with its own. No data is lost, but the earlier commit's message, metadata and author are missing from history.

This is no longer silent ([design 0018](design/0018-combined-commits.md)). A `commit` whose changes went into another commit succeeds and says so:
- Rust: `Committed { combined: true, .. }`;
- HTTP: `"combined": true` in the response;
- Python: a `ledgers.CommitCombinedWarning`;
- CLI: a note on stderr.

It also emits a `commit-combined` audit event, and the server counts `ledge_commits_combined_total`. `combined` can be a false positive for your own changes, when only another writer's were taken.

One case stays unreported: a writer whose staged changes were all published by another commit *before* it called `commit` gets `no-changes`. Staged changes record no writer, so nothing tells that writer apart from one that never wrote.

**What to do:** if commit messages matter for lineage or audit, don't commit concurrently to one branch. Use a branch per writer, or `commit_changes`, which never combines.

### Garbage collection and old commit IDs

Garbage collection (`ledge gc`, `Repository.gc`) deletes data that no branch or tag can reach, once it's older than the grace period (24 h by default). **A deleted branch, or any commit no longer on a branch, stays recoverable by its commit ID as long as GC hasn't deleted any of its data. Once GC deletes any of it, the commit is retired and gone completely** ([design 0016](design/0016-collected-commits.md)). Creating a branch or tag from it, resetting to it, merging it or reverting it fails with [`commit-collected`](errors.md#commit-collected) (HTTP 410), and so does reading its files. There are no half-built branches.

**The limit:** the grace period counts from when data was *uploaded*, not from when a branch was *deleted*. A branch deleted today whose files are older than the grace period can be retired by the next GC run. Recover deleted branches before GC runs, or run GC less often. A recovery window for deleted branches is planned ([#279](https://github.com/guarapiche-labs/ledge-rs/issues/279)).

### A busy branch has a throughput limit

Every update to a branch is one conditional write (compare-and-swap), and the object store limits how many of those a branch can do per second.

- **Merges are queued and batched** ([design 0019](design/0019-merge-queue.md)). Merges into the same branch at the same time wait in a queue and are published together, each with its own commit, in one write per batch. On local disk a branch takes about 460 merges/s in bursts; on an S3-like store, 50 merges/s sustained with a p99 under half a second ([measurements](verification/2026-12-24-merge-queue-local.md)). With several replicas, each branch's merges are routed to one replica, so one queue batches them all (design 0019, "Several replicas"); while replicas join or leave, two may briefly publish into the same branch, which stays correct.
- **Commits are not batched yet.** `commit` and `commit_changes` on one branch are one write each: dozens per second on local disk, an estimated ~10 per second on S3.

Beyond those rates, calls wait or retry more, latency grows, and some return [`concurrent-update`](errors.md#concurrent-update) (HTTP 503), which means nothing changed.

**What to do:** give each pipeline run its own branch and merge it; merges into one target scale far better than commits. For higher rates, a database-backed mode is planned ([#274](https://github.com/guarapiche-labs/ledge-rs/issues/274)).

### Replicas in another region

Object stores replicate between regions asynchronously, with no ordering across objects. A replica can hold a branch record whose commits or data haven't arrived yet. **Before promoting a replica, check it with `ledge fsck`**, and fall back to the last complete commit for any branch it reports. See [Backup and restore](backup-restore.md).

### The audit log's crash window

A branch moves first and its audit event is written afterwards. By default, events are flushed every 5 seconds, so a crash can lose up to one window of audit events (never data). Set `audit.storage.sync: true` to write each event before the response returns, at some latency cost ([design 0012](design/0012-audit-log.md)).
