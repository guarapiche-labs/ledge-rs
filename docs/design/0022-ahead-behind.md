# Merge base and ahead/behind on `Repo`, and three-dot compare

- **Status:** Accepted (PR #355). Not implemented yet
- **Date:** 2026-12-24
- **Crates:** `ledge-rs-core` (the `Repo` trait, `Repository`), `ledge-rs-server` (one read route), `ledge-rs-client` (`RemoteRepository`), `ledge-rs-ui` (Overview, Compare), `ledge-rs-py` (later)
- **Issues:** #209 (merge base on `Repo`; git-accurate ahead/behind in the Overview), #47 (three-dot compare)

## Problem

- **Ahead/behind in the Overview is approximate** (#208, #209). The UI computes it from `log` and `commit_info`:
  - first-parent chains only, so a branch that merged main back in counts main's commits as its own;
  - bounded to 200 first-parent commits (800 through merges) and 50 branches;
  - each commit read once per page view.

  `Repository::merge_base` exists, but it isn't on the `Repo` trait, so neither the UI nor `RemoteRepository` can use it.
- **Compare is two-dot** (#47): it diffs the two trees. When the base branch moved on since the head branched off, the diff shows the base's new changes as reversed changes on the head. For review, the changes since the merge base are what matter: git calls that three-dot (`base...head`).

## Design

### Two `Repo` methods
```rust
/// The best common ancestor of two refs (git's merge base), or `None` if
/// their histories don't meet.
async fn merge_base(&self, left: &str, right: &str) -> Result<Option<CommitId>>;

/// Commits reachable from `left` and not from `right` (ahead), and the
/// reverse (behind), as git counts them: through merges, not only the
/// first-parent chains. Each count stops at `limit`; the merge base is
/// always found.
async fn ahead_behind(&self, left: &str, right: &str, limit: usize) -> Result<AheadBehind>;

pub struct AheadBehind {
    pub ahead: usize,
    pub behind: usize,
    /// `ahead` or `behind` passed `limit`: that count is "at least".
    pub capped: bool,
    /// `None` only if the histories don't meet, never because of `limit`.
    pub merge_base: Option<CommitId>,
}
```
- **Refs, not ids**, like the rest of `Repo`: a branch, tag, id or expression (`main~3`).
- **Default implementations** on the trait, written with `resolve` and `commit_info` only. A third-party `Repo` (#55's adapter wraps one; others may implement it) keeps compiling, so adding the methods is **not breaking**. Both backends override them with their own implementations (AGENTS.md 8).

### The walk (`Repository`)
One walk gives both answers. It is the generation-ordered walk `merge_base` already uses (design 0001, "Merge"), extended to count:
- a max-heap by `generation` holds commits with flags `L` (reachable from left) and `R` (reachable from right);
- pop the highest. A commit with both flags is common: it isn't counted, and its parents inherit both flags. A commit with one flag counts for that side (ahead for `L`, behind for `R`), and its parents inherit that flag;
- the first commit popped with both flags is the merge base (the highest-generation common ancestor);
- **the walk stops only when every commit left in the heap has both flags** (everything older is common), or the heap is empty (the histories don't meet).

**`limit` caps the counts, never the walk.** When a side would pass `limit`, its count stays at `limit` and `capped` is set, but the walk goes on until the merge base is known. Stopping at `limit` would return no merge base for any branch further ahead than that: with `limit=1`, a branch two commits ahead of `main` would look like an unrelated history. (This note's first draft did that; Gian found it in review.)

The cost is the commits on both sides since the merge base, plus the frontier, with commits from the cache. That is the same as a merge's own base computation, which is not bounded either. The walk may stop early only once the merge base is found **and** both sides are capped: then nothing left can change the answer. **So `limit` does not bound the work** on long-diverged branches, and unrelated histories are walked in full. That is accepted: commits are small, immutable and cached, `reader`s can already walk history through `log`, and the per-principal rate limit (design 0014) applies.

*Merges.* A merge commit on a side counts once, and its second parent's commits count too unless they are common. That is git's definition: a branch that merged main back in isn't "behind" by main's commits it already has.

### The server and client
- `GET /api/v1/repos/{repo}/compare/{spec}/counts?limit=<n>` returns `{ "merge_base": id | null, "ahead": n, "behind": n, "capped": bool }`. It sits next to the existing `GET /compare/{spec}` (the diff), whose route already takes `base...head` as the single path segment `{spec}`. The role is `reader`, like `diff`. `limit` is at most 10,000 on the server, which bounds what is counted, not the walk (above).
- `RemoteRepository` implements both methods over it. `merge_base` is the same call with `limit=1`, which is correct because the limit never hides the merge base.
- The OpenAPI document and the conformance suite get a case: both backends agree on a history with a merge in each direction.

### The UI
- **Overview:** each branch's ahead/behind against the default branch comes from `ahead_behind(branch, default, 1000)`, for at most 50 branches, 8 at a time. It shows `1000+` when capped. The `Relation::{Same, Merged, Counts, Unknown}` cases map as follows, **checked in this order**: same head; ahead 0 (merged, however far behind); `capped` (counts, with a `+` on a side at the limit); no merge base (unrelated histories); counts. `capped` comes before the merge-base check, so a branch far ahead can never render as unrelated.
- **Compare** becomes **three-dot by default**: it diffs `merge_base(base, head)` against `head`, and lists the commits ahead (`log` of `head` down to the merge base). A toggle ("since the merge base" / "the two trees") keeps two-dot available, as `?mode=two-dot`. With no merge base, Compare falls back to two-dot and says why.
- The "ahead/behind" figures in Compare's header use the same call.

### Python, CLI
Not in this change. `ledge` may get `ledge compare <left> <right>` later (#195 tracks the Python typed-records work).

### Invariants
- `ahead_behind(a, b)` equals git's `rev-list --left-right --count a...b` on the same history, when not capped.
- `merge_base(a, b)` equals `Repository::merge_base` (it is the same function).
- The walk reads only commits, never trees.
- `merge_base` doesn't depend on `limit`.
- No storage format change.

## Tests
- core, on hand-built histories: linear ahead and behind; diverged; a merge of main into the branch (not behind afterwards); criss-cross merges (the merge base is one of the best bases, deterministic); unrelated histories (no merge base); a `limit` hit on each side (`capped`), **with the merge base still returned, for every `limit` from 1 up**; exactly `limit` commits ahead (not capped). Compared with a brute-force reachability count on random DAGs across seeds.
- The conformance suite through both backends, including `merge_base` over HTTP for a branch several commits ahead, and one more than 1,000 ahead; the server route (roles, the `limit` cap); the UI (Overview counts after a merge back, three-dot Compare after main moved, the two-dot toggle).

## Alternatives considered
- **Keep computing in the UI** with more bounds: still first-parent, and still a walk per page view through the generic `Repo` calls.
- **Only `merge_base` on the trait**, with the UI counting: the count is the expensive part, and the server can do it next to its commit cache.
- **`ahead_behind` without a limit:** two long-diverged branches would count their whole histories on every Overview view. (The walk to the merge base is still needed.)

## Decisions (Gian, 2026-12-25, #355)

1. **Three-dot is Compare's default,** with the two-dot toggle.
2. **The route is `GET …/compare/{spec}/counts`.**
3. **The merge base is always found;** `limit` caps only the counts.

## Sources

No external sources: git's merge-base and `rev-list --left-right --count` semantics are general knowledge; ledge's own merge-base walk (design 0001) is the starting point.

- [x] I did not consult lakeFS source code (any version) for this design.
