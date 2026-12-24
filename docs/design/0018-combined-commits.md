# Combined commits: report them, count them

- **Status:** Draft, for review
- **Date:** 2026-12-24
- **Crates:** `ledge-rs-core` (`commit`, the `Repo` trait, audit events), `ledge-rs-server` (response, metric), `ledge-rs-client`, `ledge-rs-py`, `ledge-rs-cli`
- **Issue:** #268 (F5 of the distributed-systems review). Decision: #264, question 8 (Gian, 2026-12-24)

## Problem

`commit` commits a branch's **uncommitted changes**, which everyone writing to that branch shares (design 0001, "Commit"):
1. **Seal:** move the branch's staging token to `sealed`, giving the branch a fresh token for new writes.
2. **Build:** apply the caller's sealed tokens to the head tree.
3. **Publish:** compare-and-swap the branch to the new commit, removing those tokens from `sealed`.
4. **Rebase:** on conflict, rebuild on the new head.

A caller's tokens (`mine`) are everything in `sealed` right after its own seal, so they include tokens other callers sealed first and haven't published yet.

So when A and B commit the same branch at nearly the same time:
- B can publish **A's** changes in B's commit, with B's message, author and metadata.
- A then finds none of its tokens left (`remaining` is empty) and returns the current head as a success.

No data is lost. But history attributes A's files to B, and A's message, author and metadata appear nowhere. The review reproduced it (F5). Commit metadata is used for both lineage and auditing (#264, question 8).

Decided: ledge's integrations avoid shared branches by design. Dagster and rivers write each run on a temporary branch and merge; `deltalake-ledge` commits with `commit_changes` (#271). Neither path can combine commits. For the writers that do share a branch (CLI, Python, `fsspec`, later UI writes):
- **no silent success:** the caller learns its changes went into someone else's commit;
- **track it,** with a metric and an audit event, to see whether and where it happens;
- recording every message in the combined commit, or splitting commits per writer, is **not planned** unless the metric shows a need.

## Design

### Detecting it
**A staging token doesn't belong to one writer.** Every write to the branch between two seals goes into the same token. So ledge can't tell which staged records are *yours*: they carry no writer. It can tell when changes staged before your commit were published by **another** commit.

`commit` already tracks:
- `mine`: the tokens in `sealed` right after its own seal, meaning everything staged on the branch before it committed;
- `remaining`: those still unpublished at each attempt.

Any token that leaves `remaining` without our own publish was published by someone else. So `taken = mine − remaining` at the moment we publish, or all of `mine` if nothing remains. **`taken ≠ ∅` means the commit was possibly combined:** some of the changes staged before it, maybe including the caller's own, went into another commit.

This covers both faces of F5:
- **Ours went into theirs:** B publishes the token holding A's writes; A finds nothing left. Today A silently returns the head.
- **Theirs went into ours, and ours with them:** A and B both wrote into token T1. A publishes T1 first, so B's writes are in A's commit, under A's message. B's remaining tokens (written after A's seal, if any) build a tree with no change, and today B fails with **`no-changes`**, although its writes were committed.

In both cases the caller is told it was combined. In the second, `no-changes` becomes a successful "combined" result: a build that ends up empty after tokens were `taken` isn't a no-op commit. A plain `no-changes`, with nothing taken and nothing to commit, stays an error.

**Precision:** "possibly combined" can be a false positive. A caller whose own writes all went into its own commit is still told "combined" when an older token, written by someone else, was published by another commit while it committed. Exact per-writer attribution would need every staged record to name its writer: option (c), not planned. The metric counts these "possibly combined" events, which is what #264 asked for: to see whether, and where, branches are shared at all.

### What a commit returns
`commit` returns a struct instead of a bare id (a breaking change, so 0.2.0, together with #266):

```rust
pub struct Committed {
    /// The commit that now holds the caller's changes: our own new commit,
    /// or, when they were combined, the head at the time we noticed.
    pub id: CommitId,
    /// `true` if another commit published changes staged on this branch
    /// before ours, possibly including ours (see "Detecting it").
    pub combined: bool,
}
```

- A combined commit is **not an error**: the data is committed, and the branch is consistent. The caller is still told, and decides what it means.
- When fully combined, `id` is the branch head we observed. The changes are in that head's history, but not necessarily in the head commit itself (several commits may have landed in between). Finding the exact commit would need tokens recorded in commits, which they aren't, and that's out of scope (option (c)).
- `commit_changes` never combines: it returns `Committed { combined: false, … }` for symmetry.

### Surfaces
| Surface | Report |
| --- | --- |
| Rust | `Committed { id, combined }` |
| HTTP `POST …/commits` (staged) | `201` as today, with a new field **`"combined": true`** in the response (absent or `false` otherwise) |
| Python `Repository.commit(…)` | still returns the commit id (`str`); when combined, it also emits a `ledgers.CommitCombinedWarning` (a `UserWarning`) naming the commit, so it can't pass unseen, and callers can turn it into an error with `warnings` filters. A `commit_detailed(…)` (or a typed return, with #195's typed records) can come later |
| CLI `ledge commit` | prints the commit as today, plus on stderr: `note: your changes were committed together with another writer's, in or before <id>`; exit 0 |
| `fsspec` (`auto_commit=True`) | the Python warning propagates |

### Tracking
- **Audit event:** a combined commit emits a ref event with action **`commit-combined`**. It names the branch, the head (`after`), and our sealed token, through the existing `RefObserver`. The storage and stdout audit sinks record it with the request's principal (design 0012), so "who lost attribution, when, on which branch" is answerable.
- **Metric:** the server's observer counts **`ledge_commits_combined_total{repo}`** (repository names are few; no branch label, to keep cardinality low). It's on the Grafana dashboard and in the chart's `PrometheusRule` as an informational alert, at low severity.
- Embedded use (CLI or Python on storage directly) has no metrics. The audit event reaches whatever observer the embedding application installs.

### Invariants
- A `commit` call never returns a commit that doesn't contain its changes: `id`'s history includes them.
- `combined` is `true` exactly when another commit published a token from `mine`. It can be a false positive for the caller's own writes (see "Detecting it"), never a false negative: if the caller's writes went into another commit, `combined` is `true`.
- No storage format change: tokens, sealed lists and commits are unchanged (`FORMAT = 1`).

## Tests
- core: the review's overlap test (two committers, the second publishes the first's token) now reports `combined: true` to the first. Before this change it returned the head silently (the test fails on `main`). Both write into one token and the first publishes it: the second now gets `combined: true` instead of `no-changes`. Solo and sequential commits report `false`, and a commit with nothing staged is still `no-changes`.
- audit: a combined commit emits `commit-combined` once, with the principal; the server metric increments.
- HTTP, client, Python (the warning, its message and category) and CLI (the stderr note, exit 0).
- a stress test across seeds, in debug and release, with N concurrent committers on one branch. Every call reports either its own commit or `combined: true`; no change is lost; the count of `combined` matches the commits that are missing a message.

## Open questions (for review)
1. **Python:** a `CommitCombinedWarning` while `commit()` keeps returning a `str` (proposed: no break for Python callers), or a typed result now?
2. **The metric's label:** `repo` only (proposed), or also `branch`, which is more useful but has higher cardinality?
3. **Turning `no-changes` into a combined success** when tokens were taken (proposed): agreed? It changes an error into a success for that case.

## Alternatives considered
- **(b) record all messages:** the combining commit lists every combined caller's message and author in its metadata. It needs the sealing caller's message to be stored with the token at seal time (or a second write), and it's still coarse per file. Not planned (#264).
- **(c) one commit per writer:** publish each writer's tokens as its own commit, chained. That gives exact attribution, but every staged record would need to say which writer wrote it, which may touch the frozen staging format. Not planned unless the metric shows real use (#264).
- **Make it an error:** clear, but wrong: the commit succeeded, and callers would retry and create empty commits or `no-changes` failures.
- **Only document it:** the status quo; rejected, since commit metadata is used for auditing.

## Sources

No external sources: this design follows the distributed-systems review (F5, private), the decisions on #264, and ledge's own commit protocol (design 0001) and audit log (design 0012).

- [x] I did not consult lakeFS source code (any version) for this design.
