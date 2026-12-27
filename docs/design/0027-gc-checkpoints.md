# GC checkpoints: a run costs what changed, not all of history

- **Status:** Accepted (PR #388; questions answered in #269, see [Decisions](#decisions-gian-2026-12-26-269)). Part 1 is written, the rest is not implemented yet
- **Date:** 2026-12-26
- **Crates:** `ledge-rs-core` (`gc`, `fsck`), `ledge-rs-server` (metrics, the route's options), `ledge-rs-cli`, `ledge-rs-client`, `ledge-rs-py` (options and report), `deploy/helm/ledge` (the CronJob, an alert)
- **Issue:** [#269](https://github.com/guarapiche-labs/ledge-rs/issues/269) (F7 of the distributed-systems review, High at scale; A-07 of the pre-release audit). Builds on designs [0016](0016-collected-commits.md), [0023](0023-bounded-listings.md) and [0024](0024-recovery-window.md)

## Problem

Reachable history is kept forever (Gian, #264 Q6), so history only grows. Every `gc` run reads all of it again:
- **Measured by the review** (50,000 files, one new file per commit, empty cache): 5,000 commits cost 15,107 GETs and 602 MB. A second run with nothing changed costs exactly the same. That is about 3 GETs and 120 KB per commit, so 1 million commits would mean about 3 million GETs and 120 GB **per run**.
- **It is also sequential.** `gc_mark_into` follows parents one commit at a time. At 15 ms per read, 1 million commits take about 4 hours, before any tree is read.
- **It lists every leaf of every commit's tree** (`leaf_refs`), although a commit shares almost all of them with its parent. The work grows with commits × tree size, in CPU, even when every node is cached.
- **Unreachable commits are read again on every run that deletes data** (A-07). Every lost compare-and-swap leaves one behind, so a busy lake collects many.

Target: v0.2. No storage format change: everything new is under `_ledge/gc/` (ADR 0010, section 2).

## Design

Two independent parts. Part 1 makes a **full scan** fast and needs nothing stored. Part 2 makes most runs **skip** the full scan.

### Part 1: a full scan that isn't sequential

1. **Fetch commits from the listing, not by following parents.** In a linear history, a commit's parent is only known once the commit is read, so following parents can't be parallel. But `gc` already lists `_ledge/commits/` (design 0016), which gives every id at once. It fetches them 64 at a time, keeps `(parents, tree, generation)` of each, and computes reachability in memory. A commit made after the listing is fetched when it is met.
2. **Skip subtrees already visited.** Walking a tree, a node that was visited before is not entered again: its whole subtree is accounted for. A commit then costs its **new** nodes, not its tree's size. Nodes are fetched 64 at a time, across all trees.

Rule for both: **any error aborts the run** before anything is deleted. "Visited" may only mean "read in full".

### Part 2: checkpoints

#### What a checkpoint says

A checkpoint for a commit `H` holds two facts about the **closure** of `H` (`H` and all its ancestors):
- **covered:** the id of every commit in the closure;
- **live:** the address of every data object (`data/…`) that any of those commits references.

Commits are immutable, so **both facts are true forever.** What can change is whether `H` is still reachable:
- **`H` is reachable:** everything in the checkpoint is live, and a run only has to add what the checkpoint doesn't cover.
- **`H` isn't reachable any more** (the branch was reset): the live set may hold addresses that are garbage now. Using it would keep garbage, never delete live data. The run uses an older checkpoint whose head is reachable, or a full scan.

**`H` is always a head of the default branch.** It can't be deleted, is protected by default, and rarely moves backwards. Merged branches are in its closure through their merge commits. Other branches, tags and tombstones (design 0024) are added on top in each run.

#### A run

1. List the staging tokens and commits, then read the refs and tombstones, in the order of designs 0001 and 0024.
2. Load the newest usable checkpoint (below), and check that its head is reachable.
3. **Mark the default branch.** Fetch the commits in its head's closure that aren't covered, and walk their trees. The walk starts with the nodes of the **covered parents'** trees as visited: their addresses are already in the live set. Only their inner nodes are read, to learn the ids of their leaves. What this step finds, `Δmain`, is exactly what a checkpoint for the new head adds.
4. **Mark everything else** the same way: other branches, tags, tombstones, and the records under active staging tokens. These are always read fresh, and never go into a checkpoint.
5. **Audit a sample** (below). On a mismatch, drop the checkpoint and do a full scan instead.
6. Find, retire and delete, exactly as designs 0023 and 0016 say. Every re-read of the refs marks on top of the same sets.
7. **Write the next checkpoint** if `Δmain` had at least 1,000 commits, or the last one is a week old. A dry run reads checkpoints, and never writes one.

#### Files

```
_ledge/gc/checkpoint.json              the current checkpoints, newest first (at most 3); compare-and-swap
_ledge/gc/checkpoints/<ulid>.seg       immutable segments, written before the pointer
```

A checkpoint is a list of **segments**. Each run that writes one adds a small segment with its delta. When the deltas together pass a quarter of the first segment, or there are more than 16, they are merged into a new one. So a run writes in proportion to what is new.

A segment has two sorted arrays:
- **covered:** full 32-byte commit ids. A false match here would skip a commit and lose its live data, so ids are never shortened;
- **live:** 128-bit digests of addresses, as in design 0023, where a false match can only keep garbage. They are **grouped by data shard** (`data/<xx>/`), with an index of the 256 groups.

**The grouping bounds memory.** The find pass (design 0023) already goes shard by shard. It loads only that shard's group, with a ranged read. With 100 million addresses in history, that is about 6 MB per shard, 8 shards at a time, instead of several GB for the whole set.

`checkpoint.json` records, for each checkpoint: the format version, the repository's `created_ms`, `H` and its generation, the counts, when the last full scan was made, and each segment's key, size and header hash. The header holds a BLAKE3 hash and a count for each group.

#### Why it's safe

A missing entry in `live` or a wrong entry in `covered` means **deleting live data**. So a checkpoint is only ever a shortcut:

| Risk | Defence |
| --- | --- |
| Damaged, truncated or missing segment | Every group is checked against its hash and count before use. Any failure: full scan, in the same run |
| A crash while writing | Segments are written first, the pointer last. An unreferenced segment is garbage, and is deleted after the grace period |
| Two runs at once | Segments are immutable, and the pointer moves by compare-and-swap. The loser drops its checkpoint; its deletions were still correct |
| `H` reset away | Not reachable: an older checkpoint, or a full scan |
| The repository was deleted and recreated, or restored from a backup | `created_ms` differs, or `H` isn't reachable: full scan |
| A newer version wrote it | Unknown format version: full scan |
| **A bug in this code** | The three audits below |

**Three audits, because hashes don't catch bugs:**
1. **A sample in every run.** 256 random leaves of random covered commits are read, and every address in them must be in `live`. This finds a systematic mistake in the first runs.
2. **A full scan every month** (see "The scheduled full run"), compared with the checkpoint: every address it finds in `H`'s closure must be in `live`. It also starts a fresh first segment, so mistakes can't build up.
3. **`fsck`.** It reads every reachable tree anyway, with its own code, so it checks the checkpoint for almost nothing: a new problem, `gc-checkpoint-incomplete`.

On a mismatch, `gc` discards every checkpoint, finishes the run as a full scan (which is safe), and reports `checkpoint_mismatches`. It logs an error, the CLI exits with code 7, the server exports a metric, and the chart alerts on it. An earlier run may have deleted live data, so the message says to run `fsck`.

#### The scheduled full run

- **The chart** gets a second CronJob beside the nightly one, which runs `ledge gc --delete --full`: `gc.full.schedule` (default `0 2 1 * *`) and `gc.timeZone` (default `Etc/UTC`), which also applies to the nightly run. Kubernetes has no notion of the maintainer's local time, so the zone has to be named. The two runs may overlap: "Two runs at once" above covers that.
- **Without the chart,** any scheduler can run `ledge gc --delete --full`.
- **The safety net:** a run that finds the last full scan more than 35 days old (`full_every`) does a full scan, whoever started it. 35 days leave room for a month of 31 days and a late job, so it doesn't fire where the schedule works.

#### Unreachable commits (A-07)

Design 0016 must know which unreachable commits lose data. Today that means reading each one's tree. A checkpoint can remember the answer in a form that stays true: for each unreachable, unretired commit `U`, the addresses in its tree that are **not in the checkpoint's `live`**.
- `U` loses data exactly when one of those is doomed. Its tree isn't read again.
- An unreachable commit with none, such as most lost compare-and-swaps of a merge, can never lose data while the checkpoint holds, and costs nothing.
- The record belongs to its checkpoint, and is discarded with it. It isn't derived from what is live on other branches, which can change.

### What a run costs

For 1 million commits and 10 million data objects, with 1,000 new commits since the last run. These are estimates from the per-commit figures above, not measurements:

| | Today | Full scan, part 1 | With a checkpoint |
| --- | ---: | ---: | ---: |
| GETs | 3 million | 3 million | about 4,000 (1,000 of them for the sample), plus the current tree's inner nodes |
| Data read | 120 GB | 120 GB | about 120 MB, plus the checkpoint (about 200 MB) |
| Longest chain of dependent reads | 1 million | the tree's height | the tree's height |
| LISTs | 11,000 | 11,000, or 21,000 when it deletes (design 0023) | the same |

**Listing stays complete, on purpose.** The issue proposed listing only new data keys, since ULIDs sort by time. Listing is cheap (10 million objects are 10,000 requests, a few cents) and parallel over 256 shards, while an incomplete listing depends on uploaders' clocks and needs another structure to be right. It can be added later without changing anything here.

### Options and report

- `GcOptions::full: bool` and `full_every: Duration` (default 35 days); CLI `ledge gc --full` and `--full-every`; the server's and Python's equivalents; chart values `gc.full.schedule`, `gc.full.every` and `gc.timeZone`.
- `GcReport` gains `checkpoint` (`none`, `used`, `rejected` with a reason), `commits_covered` and `checkpoint_mismatches`.
- **These types should become `#[non_exhaustive]` in 0.2.0,** with constructors. Designs 0021, 0023, 0024 and this one all add fields, and each addition would otherwise break Rust code that builds the structs. Once is enough (#360).

### Mixed versions

- An older `gc` ignores checkpoints and does a full scan. Nothing it deletes can be live, so the checkpoint stays right.
- Older readers and writers never look under `_ledge/gc/checkpoints/`.

### Order of work

One PR each, since they all change `gc.rs`:
1. **Part 1.** No new files, no new behaviour.
2. **Design 0023's `gc`:** digests, shards, two passes.
3. **Checkpoints,** with the audits and `fsck`'s check.
4. **Unreachable commits.**

### The commit graph

Git keeps a `commit-graph` file with every commit's parents, tree and generation, so that walks don't read the commits themselves. ledge can do the same: one sorted file under `_ledge/gc/`, 32-byte ids with parents, tree, generation and time.

- **What it speeds up:** `log`, `merge_base` and ahead/behind (design 0022), which today read one commit after another in a linear history; and `gc`'s own walk.
- **What it doesn't:** most of `gc`'s reads are tree nodes, about two of the three per commit. That is what the checkpoint is for.
- **It is only a cache.** Commits are immutable and content-addressed, so an entry is either right or missing. A commit that isn't in the file is read as today, so writers never have to update it: `gc` writes it, from the commits it lists anyway.

It is separate work with its own issue and its own section or design note, after the checkpoints: they share the file handling, but neither needs the other.

## Tests

- **Equivalence, the main one:** on random histories (branches, merges, resets, deletions, tags, staged writes) across seeds, a run with checkpoints deletes exactly what a full scan deletes. Interleaved with more history, over many runs, in debug and release.
- **Each defence in the table,** with a damaged byte in every part of a segment, a missing segment, a reset default branch, a recreated repository, two runs at once, and a crash before the pointer moves.
- **Each audit fires:** with an address removed from `live` and the hashes made to match, as a bug would, the sample, the full comparison and `fsck` each report it, and nothing live is deleted.
- **Cost:** a second run with nothing new reads no commit and no leaf outside the sample. A run after `n` new commits reads `O(n)` nodes. Counted with the store's request counters.
- **Designs 0016 and 0024:** their race tests, with a checkpoint in place.
- **Part 1:** the same report as today's code on the same histories, and a linear history of 2,000 commits on the S3-like store finishes in a small multiple of the reads divided by 64.

## Alternatives considered

- **Parquet for the checkpoint** (the review's leaning, and accepted as an optional dependency, #264 Q7). It isn't needed. The contents are sorted, fixed-width hashes, which don't compress and mean nothing to a reader in DuckDB. Plain arrays give the ranged reads by shard, and keep Arrow out of the core crate. With Parquet behind a feature, the lean CLI would also silently fall back to full scans.
- **ledge's own tree format.** An update would rewrite only the changed nodes, but those nodes need collecting too, and `gc` would depend on the structure it cleans up.
- **Remembering visited leaves** (the review's `seen` file). Unneeded: starting from the covered parents' trees gives the same skip, and costs the current tree's inner nodes instead of 32 bytes for every leaf in history.
- **One checkpoint per branch.** Better for lakes that work on long-lived branches they never merge. More files, and more ways for one to become unusable. `commits_covered` in the report shows whether it's needed.
- **Mark in one run, delete in the next** (the review's suggestion). It doesn't protect against a wrong checkpoint, since the next run would use the same one. The audits do.

## Decisions (Gian, 2026-12-26, #269)

1. **No Parquet.** Plain sorted files. The database mode (#274) comes later, and lakes without a database still need these files.
2. **A scheduled full run** that ignores the checkpoint and rebuilds it: a configurable cron, by default at 02:00 on the 1st of each month, with a configurable time zone (default UTC). As a safety net, `gc` also does a full run by itself when the last one was more than 35 days ago.
3. **A wrong checkpoint** is discarded, and the same run becomes a full run at once and exits with an error code. It logs an error, raises a metric with an alert, and tells the maintainer to run `fsck`.
4. **`GcOptions` and `GcReport` become `#[non_exhaustive]` in 0.2.0**, so later fields don't break users.
5. **ledge also stores the commit graph, as git does,** to speed up `log` and Compare. See "The commit graph" below.

## What this doesn't do

- **Delete tree nodes or commits** (#37). A new commit may reuse a node while it is being deleted, which needs its own protocol. The covered set will help to find candidates.
- **Retention** (#38). Dropping old history makes covered commits unreachable, so it will have to rebuild the checkpoint.

## Sources

No lakeFS material is involved. Inputs:

| Source | Accessed | What it informed |
| --- | --- | --- |
| The distributed-systems review of 2026-12-22 (private; its proposal is summarised in #269) | 2026-12-26 | The measurements; a checkpoint tied to a commit; the idea, which it took from Delta Lake's checkpoints |
| #264 Q6 and Q7 (Gian, 2026-12-24) | 2026-12-26 | History is kept forever; Parquet is acceptable |
| Designs 0001, 0016, 0023, 0024; ADR 0010; `crates/ledge-rs-core/src/repo/gc.rs` | 2026-12-26 | The current run, its ordering rules, what `_ledge/gc/` may hold |

- [x] I did not consult lakeFS source code (any version) for this design.
