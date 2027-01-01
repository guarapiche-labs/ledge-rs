# Collected commits: no branch from a commit whose data GC deleted

- **Status:** Implemented (#262)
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

Every operation that points a ref at a commit that a caller named (rather than one it just created) follows the same protocol. That covers `create_branch`, `create_tag`, `reset_hard`, the **source** of `merge`, and `revert` (the reverted commit and its parent, whose entries the undo copies):

1. **Check** the marker, only when the commit came from a commit ID or an ID prefix. A branch or tag name resolves to a reachable commit, which can't be retired at that moment. If the marker exists, fail with the new error (below).
2. **Write** the ref (create, or compare-and-swap) as today. For `merge` and `revert`, write the new commit and move the branch.
3. **Re-check** the marker, **always**. Even a branch name can be deleted, and a whole GC delete phase can run, between resolving the name and writing the ref. If the marker exists now, back out:
   - **`create_branch` / `create_tag`:** delete the ref just created (only if it still points where we put it), and fail.
   - **`reset_hard`:** compare-and-swap the branch back to its previous commit, if nobody moved it since, with a **fresh** staging token. The uncommitted changes the reset discarded stay discarded; their old token may already count as dead for GC. Then fail.
   - **`merge` / `revert`:** compare-and-swap the branch back to its previous state, under the same condition, and fail.

   The audit event is emitted only after the re-check passes, so a backed-out operation leaves no audit entry.

**Why it's safe.** GC writes the marker (step 4) *before* re-reading the refs (step 5), and deletes only after that (step 6). A writer writes its ref (step 2) *before* re-checking the marker (step 3). For any interleaving, either GC's re-read sees the ref, and the data is kept (and the writer may still back out because of the marker, which is safe), or the writer's re-check sees the marker and backs out. A ref can therefore never stay on a commit whose data was deleted.

**The one narrow window.** If another writer moves the same branch between our write and our re-check (milliseconds), the back-out's compare-and-swap fails, and the branch is left as the other writer made it. The operation still fails with the new error, and `ledge fsck` reports any `data-missing`. For this to happen, a whole GC delete phase must fall between resolving the commit and writing the ref, *and* another writer must move the same branch within milliseconds of that write.

**Cost.** One `HEAD` after every such write, and one before when the commit came from an ID. `main~3` is an ancestor of a reachable commit, so it counts as named.

### Reads at a retired commit

The data reads (`get`, `read_stream`, `read_range`, and so `get_range`) at a retired commit fail with the same error when the data object is missing, instead of a bare `not-found`. They check the marker only on a miss, so the normal path costs nothing. `list`, `stat` and `diff` read only tree nodes, which GC never deletes, so they still work at a retired commit.

### Error

A new error, **`commit-collected`**: "the commit was garbage-collected: some of its data was deleted, so it can't be used".
- **HTTP:** **410 Gone**, with an entry in `docs/errors.md` and the OpenAPI document.
- **Rust:** `Error::CommitCollected(CommitId)`.
- **Python:** `CommitCollectedError`, a subclass of `NotFoundError` so existing `except NotFoundError` code keeps working.
- **CLI:** exit code 8. Exit code 7 is already taken: an integrity check (`fsck`, `verify`) found problems.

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

## Decisions (Gian, 2026-12-23)

1. **A recovery window for deleted branches: yes, as a v0.2 follow-up ([#279](https://github.com/guarapiche-labs/ledge-rs/issues/279)), not part of this fix.** The grace period protects recent *uploads*, not recently *deleted branches*: a branch deleted a minute ago whose data is a week old can be retired by the next GC run. `delete_branch` (and `reset_hard`) will leave a tombstone (`_ledge/gc/retained/…`, with an expiry) that GC treats as a root until it expires. Implemented: [design 0024](0024-recovery-window.md).
2. **Retired commits are not marked in `log` or the UI.** History from a branch only shows reachable commits, so it would rarely matter.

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
