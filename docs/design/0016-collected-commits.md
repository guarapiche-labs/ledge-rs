# Collected commits: no branch from a commit whose data GC deleted

- **Status:** Draft, for review (#262)
- **Date:** 2026-12-23
- **Crates:** `ledge-rs-core` (GC, ref writes, errors); `ledge-rs-server`, `ledge-rs-client`, `ledge-rs-py`, `ledge-rs-cli` (the new error)

## Problem

Garbage collection deletes data objects that no branch or tag reaches and that are older than the grace period. It keeps the commits and tree nodes that refer to them (design 0001, "Garbage collection"). `create_branch`, `create_tag`, `reset_hard` and `merge` accept such a commit by ID. Each one succeeds, and the result lists files whose data is gone. A merge then spreads those files into its destination. A distributed-systems review found this (F1), and it reproduces on `main`: after GC, a branch revived from a deleted branch's commit merges into `main`, and `main` then lists a file that `get` can't read.

This blocks v0.1.0.

**Guarantee wanted (Gian, 2026-12-22):** a deleted branch, or any unreachable commit, **stays recoverable as long as GC hasn't deleted any of its data**. GC is destructive by definition: once it deletes any data object of a commit, that commit is **gone completely**. No ref may point at it again, and reads at it say so. No half-built branches.

## Design

### Retired commits

A commit whose data GC has started deleting is **retired**. Retirement is permanent and recorded as an empty marker object:

```
_ledge/gc/retired/<xx>/<commit-id>      (written with put-if-absent; never deleted)
```

- **Placement:** under `_ledge/gc/`, the operational prefix that ADR 0010 lets minor releases change without a format bump. One object per commit means checking is one `HEAD`, retiring never contends, and the set never needs rewriting. The two-hex-character shard mirrors `_ledge/commits/`.
- **Scope:** only **unreachable** commits are ever retired. A commit reachable from a branch or tag keeps all its data, so it is never a candidate.

### GC: retire exactly the commits that lose data

A run keeps its current structure (list candidates, mark from the refs, re-mark while the refs move, delete). Steps 3–5 are new.

1. **List** the data objects and staging tokens (as today), and the commits (`_ledge/commits/`, which is new).
2. **Mark** everything live from the refs, re-marking until a snapshot of the refs is stable (as today). Compute **doomed**: the unreferenced data objects older than the grace period (as today).
3. **Find the commits that lose data.** For each listed commit that is neither reachable nor already retired, read its tree's leaves, **skipping leaves already marked live** (they only hold live addresses). If any entry's address is in *doomed*, that commit is **condemned**.
   - Data addresses are unique per upload and never deduplicated (design 0001). Only a metadata-only copy re-references an old address, and it validates after writing (design 0006). So the condemned set is exactly the set of commits that would lose data.
4. **Retire** every condemned commit: write its marker (put-if-absent) **before deleting anything**.
5. **Re-read the refs.** If they changed, re-mark from the new refs (marks only grow), and drop from *doomed* any address that became live. A ref pointing at a condemned commit means a writer raced with this run. Its data then stays (it's live again), and that writer's re-check (below) undoes its ref. The marker stays: retirement is permanent, and the writer's operation fails.
6. **Delete** the remaining doomed objects (as today).

A dry run computes and reports the condemned commits without writing markers.

**Cost.** Step 3 reads only unreachable, not-yet-retired commits, and only their leaves that aren't already live. In practice these are the commits of deleted branches and of heads moved away by `reset_hard`, which is a small part of history. A retired commit is never read again. Listing commits adds one LIST per 1,000 commits per run. GC checkpoints (#269) will later remember commits that were checked and found intact, and will avoid the full listing.

### Ref writes: check, write, re-check

Every operation that points a ref at a commit that a caller named (rather than one it just created) follows the same protocol. That covers `create_branch`, `create_tag`, `reset_hard`, and the **source** of `merge`:

1. **Check** the marker. If it exists, fail with the new error (below).
2. **Write** the ref (create, or compare-and-swap) as today. For `merge`, write the merge commit and move `dest`.
3. **Re-check** the marker. If it exists now, a GC run retired the commit between steps 1 and 2:
   - **`create_branch` / `create_tag`:** delete the ref just created (only if it still points where we put it), and fail.
   - **`reset_hard`:** compare-and-swap the branch back to its previous state, if nobody moved it since; otherwise leave it and fail. A GC run that saw our ref keeps the data, because it re-marks from the refs before deleting (GC step 5).
   - **`merge`:** compare-and-swap `dest` back to its previous head, under the same condition, and fail.

**Why it's safe.** GC writes the marker (step 4) *before* re-reading the refs (step 5), and deletes only after that (step 6). A writer writes its ref (step 2) *before* re-checking the marker (step 3). For any interleaving, either GC's re-read sees the ref, and the data is kept (and the writer may still back out because of the marker, which is safe), or the writer's re-check sees the marker and backs out. A ref can therefore never stay on a commit whose data was deleted.

**Cost.** One `HEAD` before and one after, only when the commit comes from a commit ID or expression rather than from a branch or tag name. A branch or tag name resolves to a reachable commit, which is never retired. `main~3` is an ancestor of a reachable commit, so it's reachable too. Bare IDs and ID prefixes are what need the check.

### Reads at a retired commit

`get`, `list` and `diff` at a retired commit's ID fail with the same error when they hit a missing data object, instead of a bare `not-found`. They check the marker only on a miss, so the normal path costs nothing.

### Error

A new error, **`commit-collected`**: "the commit was garbage-collected: some of its data was deleted, so it can't be used".
- **HTTP:** **410 Gone**, with an entry in `docs/errors.md` and the OpenAPI document.
- **Rust:** `Error::CommitCollected(CommitId)`.
- **Python:** `CommitCollectedError`, a subclass of `NotFoundError` so existing `except NotFoundError` code keeps working.
- **CLI:** a distinct exit code.

### Compatibility

- **No format change.** Markers live under `_ledge/gc/` (ADR 0010, operational state). Commits, nodes and refs are unchanged.
- **Mixed versions:** a GC run by a version without this change deletes data without retiring commits, which is today's behavior. Run GC only from upgraded versions (noted in the release notes). Older readers ignore the markers.
- **Recovery:** branches you deleted but can still recover by commit ID keep working exactly as long as the guarantee says.

### Tests

- **The review's reproduction, inverted:** after GC, `create_branch` from the collected commit fails with `commit-collected`, `merge` with it as the source fails, and `main` is unchanged.
- **The guarantee's other half:** a deleted branch whose data is all still referenced elsewhere (for example, a branch from `main` with no new files) stays recoverable after GC.
- **Partially collected:** a commit with one surviving and one deleted file is retired, and refused.
- **Races, with controlled interleavings** (an object-store wrapper that pauses GC between steps 4 and 5, and the writer between steps 2 and 3): a ref is never left on a retired commit whose data was deleted, and data is never deleted while a ref points at it. Run with several seeds in debug and release builds.
- **A dry run** writes no markers. **`fsck`** reports nothing after GC on a clean repository.

## Open questions (for Gian)

1. **A recovery window for deleted branches?** The grace period protects recent *uploads*, not recently *deleted branches*. A branch deleted a minute ago whose data is a week old can be retired by the next GC run. If deleted branches should stay recoverable for N days, `delete_branch` (and `reset_hard`) can leave a tombstone (`_ledge/gc/retained/…` with an expiry) that GC treats as a root until it expires. Proposed as a follow-up for v0.2, not part of this fix.
2. **Show retired commits in `log` and the UI?** For example, mark history entries whose commit is unreachable and retired. That matters little, since history from a branch only shows reachable commits. Proposed: no.

## Alternatives considered

- **Check that every data object exists when a ref is written** (review option A). Correct, but it costs one `HEAD` per file of the commit, which is unbounded, and it still races with a running GC without a marker protocol.
- **Only accept commits reachable from a branch or tag** (option C). Simple and safe, but it breaks the recovery Gian wants: a deleted branch could never be revived by ID, even when its data is intact.
- **Retire every unreachable commit in every destructive run** (conservative). Cheaper (no tree walks), but it also kills commits whose data survives, so recovery would end at the next GC run rather than when data is actually lost.
- **Delete the commits themselves** instead of marking them. Commits and nodes are content-addressed and may be reused by a commit being built (design 0001), so deleting them needs its own protocol (#37). A marker is enough for this guarantee.

## Sources

No lakeFS material is involved. Inputs:

| Source | Accessed | What it informed |
| --- | --- | --- |
| Issue [#262](https://github.com/guarapiche-labs/ledge-rs/issues/262) and its reproduction test (from a distributed-systems review, 2026-12-22) | 2026-12-23 | The problem, options A, B and C |
| Gian's direction on #262 | 2026-12-22 | The guarantee |
| `crates/ledge-rs-core/src/repo/gc.rs`, design 0001 ("Garbage collection"), design 0006 (metadata-only copies), ADR 0010 | 2026-12-23 | GC's existing steps, unique data addresses, what `_ledge/gc/` may hold |

- [x] I did not consult lakeFS source code (any version) for this design.
