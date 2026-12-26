# 0001: Core data model and protocols

- **Status:** Implemented. The storage format is frozen as `FORMAT = 1` ([ADR 0010](../adr/0010-storage-format-v1.md)) and checked on every build by a golden repository fixture (#154). Measurements: [findings](../verification/2026-12-17-core-prototype.md).
- **Date:** 2026-12-17
- **Crates:** `ledge-rs-core`
- **Findings:** [verification/2026-12-17-core-prototype.md](../verification/2026-12-17-core-prototype.md)

## Problem

Milestone 1 needs Git-style versioning over object storage. The operations are: create branch; put, get, list and delete on a branch; commit; diff; three-way merge; delete branch. The milestone's "done when" criteria are:

- a failed run leaves `main` unchanged;
- a successful run appears on `main` only after the merge, as one commit;
- concurrent runs don't interfere, and conflicting merges are reported.

Constraints:

- **No database.** Everything lives in the object store. The only atomic primitive is the conditional write: `If-None-Match: *` (create) and `If-Match: <etag>` (compare-and-swap, CAS). This was verified on AWS docs and RustFS; see [ADR 0004](../adr/0004-metadata-in-object-storage.md).
- **Clean room.** Behavior comes from public docs only (see Sources).
- Must later serve the Rust API, the PyO3 wheel, an S3 gateway and a REST subset, so the core is a library, not a server.

## Overview

A repository is one storage namespace (a bucket prefix):

| Key | What | Written with |
| --- | --- | --- |
| `_ledge/repo.json` | settings: format, default branch, tree parameters | create (last, at creation) |
| `_ledge/refs/branches/<name>` | `BranchState` (JSON) | **CAS only** |
| `_ledge/refs/tags/<name>` | `TagState` (JSON) | create |
| `_ledge/commits/<xx>/<id>` | `Commit` (JSON), `id = BLAKE3(bytes)`, sharded by first byte for prefix lookup | create |
| `_ledge/nodes/<id>` | tree node (binary), `id = BLAKE3(bytes)` | create |
| `_ledge/staging/<token>/<h(path)>` | one staged record per path | overwrite (last writer wins) |
| `data/<xx>/<ulid>` | object bytes | overwrite (unique key) |

Only branch refs are mutable and shared. Everything else is either immutable and content-addressed (safe to cache forever, and to write concurrently), or private to one staging token.

## Data model

**Entry** (`path → Entry`). An entry has:
- a physical `address`;
- `size`;
- `checksum` (BLAKE3 of the bytes when they pass through ledge);
- `content_type`;
- `mtime`;
- user `metadata`.

Data objects are written once, at a random address, and never modified. Like lakeFS, several paths and versions can point at the same bytes ([internals](https://docs.lakefs.io/concepts/internals/)).

**Identity.** Diff and merge compare entries by `identity = BLAKE3(checksum, size, content_type, metadata)`. The physical address and mtime are deliberately excluded:
- re-uploading identical bytes is not a change;
- two branches that wrote identical bytes to the same path did "change it the same way", which is not a conflict.

lakeFS describes merge as comparing "presence and identity" of files. How lakeFS defines identity in detail is not public, so this is our own definition.

**Commit.** A commit stores:
- `parents` (merges list the destination first, then the source; this matches the [internals](https://docs.lakefs.io/concepts/internals/) page);
- the `tree` root;
- `generation` (1 + the largest parent generation);
- `message`, `committer`, `time`, `metadata`.

The commit ID is the BLAKE3 hash of the stored JSON. That makes it a digest of the whole commit, as lakeFS describes. ledge adds `generation` so that finding a merge base is a priority-queue walk that stops at the first common ancestor, instead of a walk over the full history.

**Branch** = a head commit plus uncommitted changes ([internals](https://docs.lakefs.io/concepts/internals/): "a pointer to a commit along with a set of uncommitted changes"). Creating a branch writes one ref, so it is zero-copy. `BranchState = { commit, staging, sealed[], seq }`, where `seq` increments on every update so no two states are byte-identical (this rules out ABA problems with ETags).

## Committed metadata: a prolly tree

lakeFS stores each commit as a two-level Merkle tree of SSTable "ranges" under a "meta-range" ([internals](https://docs.lakefs.io/concepts/internals/)). We share the goals stated there: a commit's cost should be proportional to the change, diff should be proportional to the difference, and nodes should be reused. But we use a different structure: a **prolly tree** (probabilistic B-tree, as known from Noms and Dolt). The main reason is that it is *history-independent*.

- Entries are sorted by path (bytewise) and cut into leaves. **A leaf ends right after any key whose level-salted BLAKE3 hash is below `u64::MAX / leaf_target`.** Each level above is cut the same way over the children's last keys, with a different salt per level, until one root remains.
- Boundaries depend only on keys, never on positions or on the order of edits. So **the same set of entries always produces the same root**, however it was built. This is checked by a property test: incremental apply equals full rebuild over 200 random seeds with 4 rounds each.
- Nodes are stored once under their hash. Equal subtrees are shared across commits and branches, and equal roots mean equal trees.
- Node format: `"LDT1" | level u8 | count varint | items`. Leaf items are `(path, Entry)`; inner items are `(last_key, child id, subtree count)`. The encoding is deterministic, with LEB128 varints and length-prefixed strings.

**Operations:**
- `get`: descend by binary search on `last_key`. Costs `depth` GETs; nodes are cached.
- `scan(prefix)`: load the leaf refs, then read leaves from the first candidate onward.
- `apply(changes)`: rewrite only the leaves that contain changed keys, extending a "dirty run" to the next leaf until it ends on a boundary, and re-cut the run. The inner levels are then re-cut from the leaf refs; inner levels are small, about 0.1% of the tree with default parameters. The result is byte-identical to a full rebuild.
- `diff(a, b)`: load both trees' leaf refs. Leaves present in both are skipped without being read, and the unshared leaves are merge-joined. This is correct because each key lives in exactly one leaf per tree, and a shared leaf holds identical keys and values on both sides.

**Why not fixed-size chunks** (a cut every N entries)? A single insert shifts every later chunk. Measured on 1M entries: one random insert rewrote **3 nodes with the prolly tree, and 859 of ~1,950 leaves with fixed-size chunks** (E1).

**Parameters** are fixed per repository and stored in `repo.json`. The default is `leaf_target = 512`, `inner_target = 128`: about 85 KiB leaves and 2–3 levels for 1M entries. E1 shows the trade-off. Smaller leaves make random updates cheaper but mean more objects; larger leaves mean fewer GETs per scan but more bytes per small change.

## Staging (uncommitted writes)

lakeFS keeps uncommitted metadata in a key-value store under a per-branch *staging token*, and *seals* the token when a commit starts ([internals](https://docs.lakefs.io/concepts/internals/), "Optimistic locking with KV"). We keep the token concept but store records in the object store, so the protocol has to make up for the missing database.

**Record.** `_ledge/staging/<token>/<BLAKE3(path)[..40]>` holds `{path, entry | null}`. Hashing the path keeps keys short (S3 limits keys to 1024 bytes) and spreads load across prefixes. One object per path means the object store's last-writer-wins *is* the per-path semantics; no coordination is needed between writers.

**Write protocol** (`put`, `delete`):

1. Upload the data to a fresh `data/…` key. Data goes first, so a record never points at missing bytes.
2. GET the branch and note its staging token `T`.
3. PUT the record under `T`.
4. **Validate:** GET the branch again. If `T` is still the current token, acknowledge. Otherwise retry from step 2.

*Why step 4 is needed.* Suppose the re-read at time `r` sees `T` as current. Then any seal of `T` happens after `r`, which is after the record PUT completed. The commit lists `T` only after sealing it, and S3 LIST is strongly consistent, so the commit sees the record. If instead `T` was already sealed, an in-flight commit may or may not have listed it, so we write again to the new token. Writing an already-committed record again has no effect: its identity is equal, so it doesn't change the tree.

*Evidence.* With step 4: 0 of 128,000 acknowledged writes lost across 200 randomized runs. Without it: 161 lost, in 65 of 100 runs (E3).

*Cost:* 1 data PUT + 1 record PUT + 2 ref GETs per write.

**Read path.** GET the ref. Then GET the record under the current token and each sealed token, newest first. If none exists, look the path up in the head tree. `list` merges the tree scan with all staged records.

## Commit

1. **Seal.** CAS the ref: the current token moves to the front of `sealed`, and a fresh token becomes current. Retrying this is safe, because sealing never drops a token.
2. **Build.** Read the records of our sealed tokens, apply them to the head tree, and write the commit object.
3. **Publish.** CAS the ref to the new head, removing our tokens from `sealed`.
4. **Rebase on conflict.** If the CAS fails, re-read the ref. Keep only our tokens that are still sealed (another commit may have published some of them), rebuild on the current head, and publish again. If none are left, someone else committed our changes; return their head.

**Invariants:**
- a token leaves `sealed` only through a successful publish that included its records;
- `sealed` is ordered newest-first, and every publish removes an oldest suffix, so newer writes always override older ones.

*Why step 4.* The first version failed fast on a publish conflict, which is the behavior the lakeFS internals page describes. With 3 committers running continuously, that led to livelock: **1 successful commit per run**, because every seal invalidated the others. With rebase, the same workload landed **19–27 commits on `main` per run** over 100 runs, with 0 errors and 0 lost writes (E3).

**Direct commit (`upload` + `commit_changes`).** A writer that knows its whole output, such as a pipeline run, can skip staging: upload the data, then apply all entries to the head tree and CAS in one step, with backoff on conflict. For 20,000 files the commit took **0.05 s and 40 requests, versus 3.27 s and 20,061 requests through staging**, and the write phase was 3× faster (E7). A branch with uncommitted changes is refused, as in a merge (see "Dirty destination"). **The milestone 1 run-branch pattern should use this path.**

## Merge

- **Merge base:** a priority-queue walk ordered by generation, marking ancestors of each side; the first commit reached from both sides is returned. In criss-cross histories that is one of the best common ancestors, not a virtual merge of all of them; this is noted as a limitation.
- **Three-way rules,** by path and identity, matching the public table in [internals](https://docs.lakefs.io/concepts/internals/):
  - unchanged on one side: take the other side;
  - changed the same way on both sides: keep;
  - changed differently on both sides, including change versus delete: **conflict**.
- **Strategies:** `Fail` (default), `SourceWins`, `DestWins`. These match lakectl's `--strategy source-wins|dest-wins` ([CLI reference](https://docs.lakefs.io/reference/cli/oss/)). A strategy applies to every conflict in the merge.
- **Result:** always a new commit with parents `[dest head, source]`, even when a fast-forward would be possible. That keeps "a successful run appears on main as one commit". If the source is already contained in the destination, the result is `NothingToMerge` (compare lakectl's `--allow-empty`, not implemented).
- **Dirty destination:** merging into a branch with uncommitted changes is refused (`DestinationDirty`). **Decided 2026-12-17 (Gian): merges only go into clean branches.** **Extended 2026-12-26 (Gian, #395):** any staged record makes a branch dirty, also one equal to the committed file, and `status` lists it. Such a record used to be ignored, and then hid the version a merge brought in. Reverts and direct commits (`commit_changes`) refuse a dirty branch too. The error names up to 100 of the files. The protocol could allow it (a merge only replaces `commit` and keeps `staging` and `sealed`), but this is deliberately not offered.
- **Concurrency:** the merge publishes with a CAS. On conflict it waits a jittered exponential backoff (5 ms to 500 ms, 64 attempts) and recomputes against the new head. On RustFS, 32 simultaneous merges into `main` all landed, needing 163 retries in total; the slowest took 1.6 s (E5).

## Git-style operations

Added after the first review, with the same semantics as their git counterparts.

- **Ref expressions:** `<base>` followed by any number of `~N` (the N-th first-parent ancestor) or `^N` (the N-th parent; `^0` is the commit itself). Bases are tried in this order:
  1. branch;
  2. tag;
  3. full commit id;
  4. a unique commit-id prefix of at least 4 hex digits.

  An ambiguous prefix is an error. Commits are stored under `_ledge/commits/<first byte>/<id>`, so a prefix lookup lists one directory, about 1/256 of all commits.
- **`reset(branch, scope)`:** discards uncommitted changes, for everything, a prefix or one path (lakectl's `branch reset`, [CLI reference](https://docs.lakefs.io/reference/cli/oss/)).
  - `All` swaps in a fresh staging token and drops the sealed ones. A commit racing with it finds its tokens gone and commits nothing: reset wins.
  - Path and prefix resets delete the matching staged records.
- **`reset_hard(branch, ref)`:** moves the branch to any commit and drops its uncommitted changes (git `reset --hard`).
- **`revert(branch, ref, parent)`:** a new commit that undoes another, computed as a three-way merge with base = the commit, source = its parent, destination = the branch head. If a path was changed again after the commit, that is a conflict. A merge commit needs `parent` (git `-m`). Like merge, revert refuses dirty branches. The revert commit records `ledge.revert = <id>` in its metadata.
- **Object options:** content type and user metadata on `put` and `upload`. Both are part of the entry's identity, so changing metadata is a change.

## Identity and branch protection

Added for the service (design note 0002); both live in the core so embedded clients behave the same way.

**Committer and author.**
- `Commit` records a `committer`, plus an optional `author` (git semantics: the author is the committer's claim of who made the change).
- `Repository::with_identity(committer, author)` returns a cheap handle sharing all caches and stores. The service creates one per request, with the authenticated principal as committer.

**Branch protection.**
- `RepoConfig.protected_branches` holds glob patterns (`*`, `?`). It is set to the default branch when a repository is created.
- A protected branch refuses `put`, `delete`, `commit`, `commit_changes`, `reset`, `reset_hard`, `revert` and deletion, with `Error::BranchProtected`. Merges into it are allowed.
- The patterns live in `repo.json` and are changed by compare-and-swap (`set_protected_branches`). Each handle caches them for 10 s, so a change made by one process reaches the others within 10 s.
- For embedded clients this is a guardrail: they hold bucket credentials and could write raw objects. Through the service it is enforced.

## Local store

`LocalStore` (in the `local` module) wraps `object_store`'s `LocalFileSystem` and adds compare-and-swap:
1. take an exclusive `flock` on `<root>/.ledge-cas.lock`;
2. compare the current ETag with the expected one;
3. write by atomic rename.

Only compare-and-swap takes the lock. It is safe across threads and processes on one host, not on network filesystems. Tests show exactly one winner in 32-way races (10 trials), and no lost writes with writers and committers running through two separate handles. This is for development and single-host use; ETags are `inode-mtime-size`, so a remote filesystem with coarse timestamps would weaken them.

## Garbage collection

`Repository::gc(GcOptions { grace, dry_run })`. The CLI is `ledge gc [--grace 24h] [--delete]`. It is a dry run unless asked otherwise.

**Order matters.**
1. **List the candidates first:** staging tokens and data objects. A candidate exists before the refs are read. If the refs read later do not reference it, it is truly dead, because tokens never come back once dropped. Anything created after the listing is not a candidate at all.
2. **Mark from the refs:** every branch and tag, every reachable commit (the whole history is retained, with no retention policy yet), each distinct leaf for live data addresses, and the staged records of referenced tokens.
3. **If the refs moved during marking, also mark from the new refs.** Marks only ever grow, so this is always safe, and it is incremental: commits and leaves already seen are skipped. After at most 5 rounds GC proceeds; it never gives up. (The first version restarted from scratch and gave up after 5 restarts. Under steady commits that failed in most release-mode runs.)

**What is collected:**
- **Data objects** that are unreferenced and older than `grace` (since upload). Each upload gets a fresh ULID address and is never deduplicated. Only two things can reference an old address again: a client that uploads, then waits longer than `grace` before `commit_changes` (`grace` must exceed that delay; default 24 h), and a **metadata-only copy** ([design 0006](0006-filesystem-operations.md)). A copy validates after it writes that its source still references the address, and checks with a `HEAD` request that the data exists when the source is a bare commit id. Design 0006 explains why that keeps GC safe.
- **Staging tokens** that no ref references, once they have been **seen dead for at least `grace`**. The grace period counts from death, not birth: a token can be days old yet alive on an idle branch, then die in a commit while someone is still reading it. Each run records first-seen-dead times in `_ledge/gc/dead-tokens.json` (updated with compare-and-swap; a dry run reads it but does not write). Readers also tolerate a staged record that disappears between LIST and GET, which `reset` can cause too.

**Not collected yet: tree nodes and commits.** They are content-addressed. A commit being built can reuse an old, currently unreachable node without rewriting it, because the create-only write finds that it exists. A concurrent delete would then leave the new commit pointing at a missing node. Collecting them safely needs either a conditional delete or a mark-epoch protocol. Metadata is small (about 166 B per entry), so this is deferred.

**Tested:**
- deleted-branch data is collected while every file in history stays readable;
- dead tokens are collected after `reset` and commit, and a token's grace period starts when it dies;
- the grace period protects pending uploads;
- three GC runs alongside writers and committers lose nothing (`tests/gc.rs`). This test passed 50 of 50 runs in release mode and 20 of 20 in debug after the fixes above; before them it failed in CI.

## Repository creation

Write in this order: empty tree, initial commit, default branch, and `repo.json` **last** (create-only). A crash leaves only unreachable objects, never a half-visible repository. lakeFS uses the same "create dependents first" idea for its KV partitions ([internals](https://docs.lakefs.io/concepts/internals/)).

## Format stability

`FORMAT = 1` is frozen from v0.1.0 ([ADR 0010](../adr/0010-storage-format-v1.md)). The golden repository in `crates/ledge-rs-core/tests/fixtures/format-v1/` (#154) is checked on every build by `crates/ledge-rs-core/src/format_v1.rs`. It holds branches, a tag, a multi-level tree, a merge, signed commits with an author and metadata (including escaped characters), a non-ASCII path, a deletion and uncommitted changes. Two tests run against it:
- **Behaviour:** every build must open it and get the same refs, listings, log and diff as recorded in `expected.json`. It must also read the same bytes and metadata, report `fsck` clean (data re-hashed), and verify every signature.
- **Bytes:** every commit, tree node and `repo.json` must re-encode to the exact stored bytes, and every id must equal the hash of those bytes.

A failure means the change would break existing repositories. It needs `format = 2` and an ADR, never a regenerated fixture.

## Differences from lakeFS (as publicly documented)

| Topic | lakeFS (docs) | ledge-rs |
| --- | --- | --- |
| Refs and staging | KV store (PostgreSQL/DynamoDB/…) | object store, CAS on refs; staging records as objects |
| Committed metadata | two-level SSTable ranges + meta-range | multi-level prolly tree, history-independent |
| Commit on conflict | "first one fails" | rebase and retry |
| Batch writes | not compared (we did not read those docs) | `commit_changes` core primitive |
| Identity | "presence and identity" (details not public) | content checksum + size + type + metadata |

## Known limitations and open questions

1. **Staged commits cost one GET per staged path.** This is fine for thousands of files, slow for hundreds of thousands. Options: staging compaction (fold sealed tokens into a tree, as lakeFS Enterprise does according to the docs), or batch records. `commit_changes` avoids it for pipeline runs.
2. **The write path makes 4 sequential requests** (data PUT, ref GET, record PUT, ref GET). On AWS that is about 4 × 10–30 ms. The data PUT and the first ref GET could run in parallel.
3. **Garbage collection is partial:** data objects and staging tokens are collected; tree nodes and commits are not (see "Garbage collection").
4. **Hot-branch merges cost O(n²) work** under contention. That is fine for tens of concurrent merges; a merge queue would be needed beyond that.
5. ~~`LocalFileSystem` has no CAS~~: solved by `LocalStore` (see "Local store").
6. **Not implemented yet:** `squash`, `allow-empty`, compression of nodes (about 166 B per entry uncompressed). Ref expressions, id prefixes, `reset`, `revert` and object options were added later; see "Git-style operations".
7. **Criss-cross merges** use a single merge base.

## Alternatives considered

- **A SQL or KV database for refs and staging** (lakeFS's choice). Simpler concurrency, but a server to run. Kept possible behind a future trait; not needed so far.
- **One staging log object per write batch, ordered by ULID.** Fewer GETs, but last-writer-wins would follow client clocks, which breaks causality between clients. Per-path records use the store's own ordering.
- **Lock files instead of CAS.** These need lease expiry and clock assumptions; CAS needs neither.
- **Fixed-size or Git-style per-directory trees.** Fixed-size chunks shift on every insert (E1). Per-directory trees degrade on very large flat prefixes, such as Hive partitions with thousands of files.

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| <https://docs.lakefs.io/concepts/internals/> | 2026-12-17 | Data model terms; branch = commit + uncommitted changes; physical addresses; merge table; strategies; meta-range/range design goals; staging tokens and sealing; optimistic commit; creation ordering |
| <https://docs.lakefs.io/concepts/architecture/> | 2026-10-17 | Components, metadata stores, data path |
| <https://docs.lakefs.io/reference/cli/oss/> | 2026-12-17 | `merge` flags (`--strategy`, `--squash`, `--allow-empty`); `commit` flags; `branch reset` and `revert` semantics |
| <https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html> | 2026-12-17 | Conditional write semantics, 412 vs 409 |
| `object_store` 0.14.3 crate source (Apache-2.0/MIT, not lakeFS) | 2026-12-17 | `PutMode`, mapping of 409/412, which backends support CAS |
| Prolly trees (Noms, Dolt) | general knowledge, not consulted | Content-defined chunking of sorted keys |

- [x] I did not consult lakeFS source code (any version) for this design.
