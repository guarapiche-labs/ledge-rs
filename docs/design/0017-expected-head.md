# Expected head for batch commits: no silent overwrite between concurrent writers

- **Status:** Accepted (PR #321). Implemented for 0.2.0 (#266), with the open questions answered as proposed
- **Date:** 2026-12-24
- **Crates:** `ledge-rs-core` (`commit_changes`, the `Repo` trait, errors), `ledge-rs-server` (the commit endpoint, OpenAPI), `ledge-rs-client`, `ledge-rs-py` (`commit_files`), `ledge-rs-cli` (error display)
- **Issue:** #266 (F2 of the distributed-systems review). Decisions: #264 (Gian, 2026-12-24)

## Problem

`commit_changes` applies its changes to whatever the branch head is at the moment it commits (`repo/commit.rs`). It never checks whether the caller's view of the branch is still current. Two writers that read the same head and both update `orders.parquet` both succeed; the second change silently replaces the first. The first is still in history, but nothing told anyone. The review reproduced it (F2, rated **High**).

Merges don't have this problem: a merge computes a three-way result against the merge base and reports conflicts. The batch path is the one that must learn to check.

Decided by Gian (#264, question 3):
- **strict by default:** a caller states the head it based its changes on, and can't forget to;
- **the default check is per path:** fail only if one of the caller's own paths changed since that head, so jobs writing *different* paths to the same branch (one partition each) don't fail each other;
- an explicit option fails if the branch moved at all.

It's a breaking change, so it ships in **0.2.0** (a minor bump while below 1.0).

## Design

### The expected head
A new type in `ledge-rs-core`, exported from the crate root:

```rust
/// What a batch commit assumes about the branch it commits to (design 0017).
pub enum ExpectedHead {
    /// Fail if any of the commit's paths differs between this commit and the
    /// branch head: the default way to commit.
    Paths(CommitId),
    /// Fail if the branch head is not exactly this commit.
    Exact(CommitId),
    /// No check: apply to whatever the head is (today's behaviour). Explicit,
    /// so it's never the accidental default.
    Any,
}
```

`commit_changes` (on `Repository` and on the `Repo` trait, so both backends) takes it as a **required** parameter:

```rust
async fn commit_changes(&self, branch: &str, changes: BTreeMap<String, Option<Entry>>,
                        expected: ExpectedHead, message: &str, metadata: BTreeMap<String, String>,
                        author: Option<String>) -> Result<CommitId>;
```

### The check
`commit_changes` already retries: it reads the head, applies the changes, writes the commit, and compare-and-swaps the branch, retrying with backoff if the branch moved. The check runs **on every attempt**, after reading the head `H` and before applying:

| `expected` | Passes when | Cost |
| --- | --- | --- |
| `Exact(E)` | `H == E` | none |
| `Paths(E)` | `H == E`, or for **every** path `p` in `changes`: the entry at `p` in `E`'s tree equals the entry at `p` in `H`'s tree (both absent counts as equal) | one lookup per changed path in each of the two trees, cached nodes shared; no full diff |
| `Any` | always | none |

- **Equality** is `Entry::same_as`, the identity used everywhere else: checksum, size, content type and metadata. Writing the identical bytes is no change, as in diffs.
- **Paths are exact keys.** A change to `a/b.csv` and a change to `a/c.csv` don't conflict; a delete (`None`) counts as a change to that path.
- **The check compares content, not ancestry.** If the branch was reset to an unrelated commit whose `orders.parquet` happens to equal `E`'s, `Paths(E)` passes, because the caller's input is still what it saw. `Exact` is for callers that care about ancestry.
- **Unknown `E`:** a commit id that doesn't exist is `not-found`, as for any ref. A retired commit (design 0016) is allowed: only its tree's entries are read, not its data.
- **Once the check passes** on an attempt, the rest is unchanged: apply, write, compare-and-swap. If the compare-and-swap loses, the next attempt re-reads the head and checks again. That closes the race between check and publish, because the publish only succeeds against the head that was checked.

### The error
A new error, `Error::HeadMoved { branch, expected, head, paths }`:
- `paths`: the caller's paths that changed, sorted (empty for `Exact`).
- Server: **`409 head-moved`**, with `expected`, `head` and `paths` in the problem document, like `merge-conflict`'s `paths`. It's a new problem type in `docs/errors.md`.
- Client: maps the problem back to the same error.
- Python: `ledgers.HeadMovedError` (a `ConflictError` subclass, so existing `except ConflictError` handlers see it), with `.paths`, `.expected` and `.head`.
- CLI: `ledge: branch <b> moved from <expected> to <head>; changed: <paths>`, with exit code 3 (the conflict code).

What a caller does about it is its choice: re-read and recompute, merge by hand, or give up.

### Surfaces
| Surface | Today | After |
| --- | --- | --- |
| Rust `Repo::commit_changes` | no check | `expected: ExpectedHead`, required |
| HTTP `POST /repos/{repo}/branches/{branch}/commits` with `changes` | no check | body field **`expected_head`**, required when `changes` is given: a commit id, or `"any"`. Optional field **`check`**: `"paths"` (the default) or `"exact"`. Missing → `422 invalid-argument` naming the field |
| Python `Repository.commit_files(branch, files, message, …)` | no check | keyword argument **`expected_head`**, required: a commit id (`repo.resolve(branch)` taken before preparing the data), or `"any"`; `check="paths"` by default |
| CLI | doesn't use the batch path | only the error display |

The staged path (`commit`) is unchanged; F5 (#268, design 0018) covers its own problem.

### Interplay with retries (F3, #267)
A caller that times out and retries has a problem: if the first attempt did commit, the retry sees the head moved and *its own* paths changed, and fails with `head-moved` although its data is there.
- Until #267 (idempotency keys) lands, this is **documented**: after a timeout, a `head-moved` whose `head` contains your commit (check `log`) means the first attempt succeeded.
- #267 resolves it: a retry with the same key returns the original commit, before any head check.

### Invariants
- With `Paths(E)` or `Exact(E)`, a successful commit never changes a path whose content differed between `E` and the head it was published on. That is exactly F2's lost update, now impossible.
- `Any` behaves as today.
- The check reads only trees (no data), and adds no storage writes.
- The audit event of a successful commit records the expected head and the check used. Its `before` is still the actual previous head.

## Migration (0.2.0)
- Breaking: the Rust signature, the HTTP body (a required field when `changes` is sent), and Python's `commit_files`. They go in one release with the changelog marked breaking (`feat!:`).
- **Server compatibility window:** for one minor version, an HTTP request **without** `expected_head` is accepted as `"any"`, with a `Deprecation` response header and a log warning. That gives deployed clients time to upgrade. 0.3.0 makes the field required.
- Docs: `docs/consistency.md` (the F2 limit becomes a guarantee, under the conditions above), the Python and Rust quick starts (they show `expected_head`), and `docs/errors.md`.

## Tests
- core: two writers from the same head, same path → the second gets `HeadMoved` with that path (F2's reproduction, failing before this change); different paths → both succeed; `Exact` fails on any move; `Any` keeps today's behaviour; a reset to an unrelated commit with equal content passes `Paths`; deletes count as changes; an unknown expected commit is `not-found`.
- the same through the `Repo` conformance tests (both backends), the server (status, problem fields, the compatibility window's header), and Python (exception type and attributes).
- a concurrency stress test across seeds, in debug and release: N writers on disjoint paths all succeed; N writers on one path, exactly one succeeds per round of heads.

## Decisions (PR #321 approved as proposed; #266)
1. **The compatibility window:** for 0.2.x, `ledge-server` accepts HTTP requests without `expected_head` as `"any"`. It answers with `Deprecation: @1798070400` (RFC 9745: deprecated since 2026-12-24) and logs a warning. 0.3.0 requires the field.
2. **Names:** `expected_head` with `check: "paths" | "exact"` over HTTP and in Python; `ExpectedHead::{Paths, Exact, Any}` in Rust.
3. **`HeadMovedError` subclasses `ConflictError`** in Python, so existing handlers catch it. Like `ConflictError`, `args[1]` lists the paths.

Found while implementing:
- `expected_head` or `check` **without `changes`** (a staged commit) is refused with `422`: the staged path doesn't check, and silently ignoring the field would look like protection. So is `check` with `"any"`, or without `expected_head`.
- Python's `check` defaults to `None` (meaning `"paths"`), so `check` with `"any"` can be refused there too.
- The audit event carries `expected_head` (when one was named) and `check` (`paths`, `exact` or `any`) for batch commits. Both fields are left out for every other operation, so older events and readers are unaffected.

## Alternatives considered
- **Optional expected head, no check by default** (the issue's original title): it leaves the silent overwrite as the easy path. Rejected: strict by default (#264).
- **Fail whenever the branch moved** as the default: correct, but parallel partition writers would fail each other constantly. Kept as `Exact`.
- **Compare the whole trees** (a diff of `E` against the head): the result is the same for the caller's paths, but it costs a diff of everything that changed on the branch. The per-path lookup only touches the caller's paths.
- **Merge semantics** (three-way per path, like `merge`): more permissive, but it changes what `commit_changes` means. Callers who want that can commit to a branch and merge.

## Sources

No external sources: this design follows the distributed-systems review (F2, private) and the decisions on #264. ledge's own `commit_changes`, `merge` and error handling are the starting point.

- [x] I did not consult lakeFS source code (any version) for this design.
