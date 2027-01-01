# Staging compaction: commit cost that doesn't grow with staged records

- **Status:** Implemented (#39)
- **Date:** 2026-12-25
- **Crates:** `ledge-rs-core` (staging, commit, a `compact` operation); `ledge-rs-server` (a background trigger, a route); `ledge-rs-client`, `ledge-rs-cli`, `ledge-rs-py` (`compact`)
- **Issue:** [#39](https://github.com/guarapiche-labs/ledge-rs/issues/39); design 0001, "Known limitations" 1

## Problem

Uncommitted writes are one record per path, `_ledge/staging/<token>/<h(path)>` (design 0001). Nothing coordinates between writers, which is what makes staged writes cheap. But everything that reads **all** of a branch's uncommitted changes pays one GET per record:
- **commit:** LIST the token, then GET every record, then build;
- `list`, `uncommitted` and `diff` on a branch;
- the dirty check of a merge.

E7 measured it: committing 20,000 staged files took 3.27 s and 20,061 requests, against 0.05 s and 40 requests for `commit_changes` (direct). On S3 that projects to about 5 s per staged commit of 20k files. `commit_changes` avoids it for pipelines that know their outputs, but tools that write through staging (fsspec, `ledge put`, an S3 gateway later, #53) can't use it.

Target: v0.2. The durable storage format (`FORMAT = 1`) is unchanged (additive `compacted` field on `BranchState`); older versions can read a compacted branch (see "Mixed versions" for the one limit). The Rust API change (`BranchState.compacted` and `ProblemKind::StagingCompactionMismatch`) is breaking and targets `0.2.0` (#360).

## Design

### Compacted tokens

**Compaction** turns a sealed token's records into a few sorted **segments**, plus an index:

```
_ledge/staging-compact/<token>/<ulid>/index.json   { v, records, segments: [{ key, first, last, count, blake3 }] }
_ledge/staging-compact/<token>/<ulid>/<n>.jsonl    sorted by path: {path, entry | null} per line
```

- **Segment size:** at most **10,000 records or 4 MiB**, whichever comes first. The byte bound matters for entries with large user metadata.
- **`<ulid>`** names one compaction run. A token can be compacted again after a `reset` (below), and the new run must never mix with the old one's files.
- **Placement:** a **new operational prefix**, `_ledge/staging-compact/`, which ADR 0010 section 2 lets a minor release add. Not inside `_ledge/staging/<token>/`: every released version lists that whole prefix and decodes each object as a staged record, so an `index.json` there would make it fail every read and commit on the branch.
- **GC** deletes a token's compaction prefix together with the dead token, and any compaction prefix whose token no longer exists. An older GC leaves segments behind as garbage, which the next upgraded run collects.
- **The records are kept.** Compaction never deletes a record. So a reader that ignores compaction (an older version, or a code path not yet converted) still reads the records and gets the same answer, only slower.
- **`BranchState` gets one optional field,** `compacted: BTreeMap<String, String>`: each sealed token that has an index, and the `<ulid>` of the run to use. It is additive with `serde(default, skip_serializing_if = "BTreeMap::is_empty")`, as ADR 0010 allows for refs. An older version that rewrites the branch drops the field. Its tokens then just count as uncompacted again, which is correct.
- **Mixed versions:** one operation of an older version isn't safe next to compaction. Its `reset` of a path deletes the raw record without the new compare-and-swap (below), so an upgraded reader would still see the change in a segment. So compaction must only be switched on once every writer is upgraded. It is off by default, and the setting's documentation says this.

### The operation

`compact(branch)`:
1. **Seal**, exactly as a commit's step 1: the current token moves to the front of `sealed`, and a fresh token becomes current.
2. **Read** the sealed token's records (LIST, then GET each: the cost moves here, off the commit's critical path).
3. **Write** the segments, then the index (create-only puts, under a fresh `<ulid>`).
4. **Mark:** on every attempt, in this order:
   1. read the branch (state and version). If the token is no longer in `sealed`, a commit published it, or a `reset` of everything dropped it: abandon;
   2. **LIST the token's records again** and compare them with the set the segments were built from. If any is gone, a `reset` of a path or prefix deleted it: abandon, and leave the token uncompacted;
   3. CAS the branch at exactly the version read in (1), adding the token to `compacted`. If the CAS loses, start again at (1).

   Abandoned segments are garbage, and GC deletes them with the token. Why step 2 is needed: see "`reset` of a path or prefix".

Only sealed tokens are compacted. The current token changes with every write, and sealing is what makes a token's set of records final.

**Why the record set is final.** A staged write validates that its token is still current *after* its record PUT (design 0001, step 4). If the seal came before that validation, the writer writes the record again to the new token. So every record that a writer acknowledged in token `T` was stored before `T` was sealed, and compaction's LIST (after the seal, and LIST is strongly consistent) sees it. A late record that lands in `T` after the LIST was also written again to a newer token, which overrides `T`. This is the same argument that makes commits correct today.

### Readers

| Reader | Uncompacted token | Compacted token |
| --- | --- | --- |
| Commit build | LIST + GET per record | GET the index + GET each segment (about `records / 10,000` requests) |
| `list`, `uncommitted`, `diff`, dirty check | LIST + GET per record | the same index and segments |
| `stat` / `get` of one path | GET one record | GET the index, then the one segment whose `[first, last]` covers the path. Both are immutable and cached by `blake3`, so after the first read it costs nothing |

Tokens are still applied newest first, so a newer record always wins over an older segment, as it wins over an older record today.

**Commit's rebase** (design 0001, step 4) keeps "our tokens that are still sealed", compacted or not. The publish CAS removes published tokens from both `sealed` and `compacted`.

### `reset` of a path or prefix

Today it deletes the path's raw record from each of the branch's tokens. The raw records are still there after compaction, so it still can. It then makes sure no segment brings the change back:

1. **Delete** the raw records from every token, as today.
2. **CAS the branch, always:** bump `seq`, and drop every sealed token from `compacted`. Retry until it lands. For those tokens, readers go back to the raw records.
3. **Emit** the `reset` audit event, with the path or prefix (new; see below).

The call succeeds only after step 2, so an acknowledged `reset` is visible to every reader. `reset` of a path is a rare, manual undo, so losing a token's compaction is a fair price. The next compaction can fold the token again.

**The CAS is needed even when no token is compacted,** because a compaction may be running:
- if `reset`'s CAS lands **before** compaction reads the branch (Mark, step 1), its deletes are complete, so compaction's second LIST (step 2) misses the record, and it abandons;
- if it lands **between** that read and compaction's CAS, compaction's CAS fails on the version, and it starts again, as above;
- if it lands **after** compaction's CAS, it drops the token that compaction just added.

In every order, no segment holding the reset change stays in use. Deleting *after* the CAS would not be safe: compaction could read the branch and list the records between the two, see the record still there, and mark a segment that contains it.

**A crash between 1 and 2** leaves the change visible through a segment, although its record is gone. The call never succeeded, and calling it again finishes the job (deleting a missing record is a no-op).

**The audit event is new.** Only `reset` of everything emits one today: a path or prefix `reset` moves no ref, and leaves no trace. It now emits `op: "reset"`, with the unchanged head as `before` and `after`, and the paths whose records it deleted (bounded by `audit.maxPaths`, like a commit's). This can ship ahead of compaction, with design 0012's table of events updated.

`reset` of everything (a fresh token, no sealed ones, nothing compacted) is unchanged.

### When it runs

- **Explicitly:** `Repository::compact(branch)` (and `RemoteRepository`, through `POST /api/v1/repos/{repo}/branches/{branch}/compact`, for writers), `ledge compact <branch>`, and `repo.compact(branch)` in Python. A job that stages many files can call it before committing.
- **In the server, automatically:** a replica counts the staged writes it accepts per branch since that branch's last seal. Above a threshold (a flag and a chart value, `staging.compactAfter`), it compacts that branch in the background, at most one compaction per branch at a time. The counter is per replica and approximate. A missed or doubled compaction costs time, never correctness. **The default is 0 (off)** until it has been measured on real S3. The intended default after that is 10,000.
- `Repo` gets `compact` with a default implementation that does nothing, so third-party implementations keep compiling. Both backends override it, and `conformance.rs` gets a case.

### Cost, for E7's 20,000 staged files

With automatic compaction switched on at 10,000, the two full tokens are compacted in the background while the writes go on. The commit then reads 2 indexes, 2 segments and the tail token (at most 10,000 records, usually far fewer). That is a few dozen requests instead of 20,061 on the critical path. The total work doesn't shrink: compaction still reads every record once. It moves out of the commit.

### `fsck` and GC

- **GC marks exactly as today,** from the records of referenced tokens, which are still there. Only its deletion learns the new prefix (above).
- **`fsck`** checks each referenced index: the segments exist, their `blake3` matches, and they are sorted and inside their `[first, last]`. It also samples a few segment lines against their records (`staging-compaction-mismatch`).

### Concurrency summary

| Race | Outcome |
| --- | --- |
| Compaction vs. a commit that seals | Each seals its own token. Compaction's CAS fails, it re-reads, and it marks its token if that is still sealed. The commit's rebase keeps its own tokens |
| Compaction vs. a commit that publishes the token being compacted | Compaction finds the token gone and abandons. The segments are garbage until GC |
| Compaction vs. staged writes | The writes go to the new current token (step 1 sealed the old one) |
| Two compactions of one branch | Each seals and compacts its own token; both marks land (the CAS retries) |
| `reset` of a path or prefix vs. compaction | The reset wins in every order (above): compaction abandons, or its mark is dropped |
| `reset` of a path or prefix vs. a commit | As today: whichever compare-and-swap lands first wins. A commit that already read the record may publish it |
| `reset` of all vs. compaction | `reset` drops every sealed token. Compaction's mark finds its token gone and abandons |

### Tests

- **Equivalence:** `list`, `diff`, `stat`, `commit` and the dirty check give the same results with and without compaction, on random staged histories across seeds.
- **`reset` of a path vs. compaction,** with the pausing test store, at each point of the argument above: the reset change never comes back.
- **No clobber:** stage `x`, compact, `reset` `x`, let another writer's `commit_changes` move `x` to a newer version, then commit. The newer version stays.
- **Races** of the table above, seeded, in debug and release. **Cost:** a commit of 20,000 staged records after compaction makes a few dozen requests.
- **Old readers:** with `compacted` stripped from the branch, every result is the same, and `_ledge/staging/<token>/` never holds anything but staged records.

## Alternatives considered

- **`reset` of a path staging the head's current entry** (this note's first draft). It breaks: `commit_changes` can move the head from v1 to v3 while the staged v1 waits, and the next `commit` puts v1 back over v3, although the user had reset the path. Gian found it in review, and a test on `main` confirms the sequence.

- **A prolly tree per compacted token** instead of segments. Point reads would be log-time, and a diff against the head could skip shared subtrees. But the nodes would sit in `_ledge/nodes/`, the frozen, never-deleted namespace, or need a second node namespace. Sorted segments are simpler, and enough for "read them all". This can be revisited if staged diffs become hot.
- **Writers batching records** (one object per writer per second). That needs coordination between writers, or loses per-path last-writer-wins.
- **Deleting records after compaction.** That would save storage, but older readers would see uncommitted changes vanish, and GC would have to read segments. Storage for staged records is small, and dead tokens are already collected.
- **Compacting at commit time.** The commit already reads every record. Doing it there saves nothing.

## Decisions (Gian, 2026-12-25, #381)

1. **Segments are bounded by count and bytes:** 10,000 records or 4 MiB.
2. **Automatic compaction is off by default** until it is measured on real S3. Then 10,000.
3. **`reset` of a path or prefix deletes the raw records and drops the token from `compacted`,** instead of staging the head's entry.
4. **It emits an audit event.**

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| <https://docs.lakefs.io/concepts/internals/> (via design 0001) | 2026-12-17 | Staging tokens and sealing, the terms this design keeps |
| `docs/verification/2026-12-17-core-prototype.md` (E7), design 0001 ("Staging", "Commit", "Known limitations"), ADR 0010, `crates/ledge-rs-core/src/repo/{staging,reset}.rs` | 2026-12-25 | The cost being removed, the write protocol's ordering, what `_ledge/staging/` and refs may add |

Compaction into segments, the `compacted` field, and `reset`'s protocol are this project's own design.

- [x] I did not consult lakeFS source code (any version) for this design.
