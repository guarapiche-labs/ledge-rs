# Idempotency keys: a retried commit or merge lands once

- **Status:** Accepted (PR #347). Not implemented yet
- **Date:** 2026-12-24
- **Crates:** `ledge-rs-core` (commits, merges, the merge queue, staged writes, GC), `ledge-rs-server` (the `Idempotency-Key` header), `ledge-rs-client`, `ledge-rs-py`, `ledge-rs-cli`
- **Issue:** #267 (F3 of the distributed-systems review, High). Also fixes F10 (#270) for writes. Builds on #266 (design 0017) and #268 (design 0018); the merge queue (#135, design 0019) relies on it for clients that time out.

## Problem

A client that times out, or loses the response, can't tell whether its request landed. Retrying counts as a new request:
- **commit_changes / commit / revert:** a retry applies the changes again. If another writer changed the path in between, the retry puts back the old value over the newer one (F3, reproduced by the review).
- **merge:** a retry of a merge that landed returns `nothing-to-merge`. That's safe, but the caller sees an error for a merge that worked. With the merge queue, a merge can land after its caller gave up (design 0019, "Clients that time out").
- **put / delete (staged writes):** the write's own internal retry can apply a write twice (F10, #270). A writer that stalls between staging its record and validating the token stages it again after a commit published it, and so overwrites a newer committed write: old, new, old. `crates/ledge-rs-core/tests/stalled_put.rs` reproduces it.

With #266, a retried `commit_changes` whose first attempt landed fails with `head-moved`, naming its own paths. It no longer silently overwrites, but it still reports a failure for a success.

The client's automatic retries are not the issue: it retries only `429` and `503 concurrent-update`, which the server sends when nothing ran. This is about retries by the application.

## Design

### Two separate fixes
1. **Keyed requests** (commit, commit_changes, merge, revert): the caller sends an idempotency key. A request whose key already produced a commit on that branch returns that commit instead of running again.
2. **Staged writes recognise their own committed record** (put, delete; F10). This is internal to the write protocol, and needs no key: see "Staged writes" below.

### The key
- An opaque string chosen by the caller, 1–128 printable ASCII characters (a UUID is typical). It is scoped to **one repository and one branch**: the same key on another branch is another request.
- HTTP: the `Idempotency-Key` request header, the name the IETF draft for idempotency in HTTP APIs uses. Rust: `Repository::with_request_key(key)` (and the same on `RemoteRepository`), a handle carrying the key, like `with_identity` and `with_context`, so no `Repo` signature changes. Python: a keyword argument `idempotency_key=` on `commit`, `commit_files`, `merge` and `revert`. CLI: `--idempotency-key`.
- Requests without a key behave as today.

### What is stored
1. **In the commit**, under the reserved metadata key `ledge.request-key`, with the key's value. User metadata with that name is refused (`invalid-argument`). Commit metadata already exists, so `FORMAT = 1` is unchanged (ADR 0010). The key then shows in `log`, which helps auditing.
2. **A request record**, `_ledge/requests/<BLAKE3(branch "\0" key)>`, JSON:
   `{ "branch", "key", "op", "fingerprint", "first_seen_ms", "start_generation", "commit": null | <id> }`.
   It is operational state (ADR 0010, §2: "a minor release may add new operational prefixes"), not history. It records when the key was first seen (`first_seen_ms`, and `start_generation`: the generation of the branch's head, read **before** the claim), and the result once known.

`fingerprint` is BLAKE3 of the operation and its arguments (the changes, the merge source and strategy, the message and metadata). Each changed path counts with its entry's **identity** (`Entry::identity`: checksum, size, content type and user metadata), **never its address or modification time**. A retried `commit_files` uploads its files again, to new addresses. With the address in the fingerprint, every such retry would be refused as a different request. A key reused with different arguments is a caller bug, and fails with `422 idempotency-key-reused`, as the IETF draft recommends.

### The protocol (commit, commit_changes, merge, revert)
1. **Claim.** Read the branch's head, then `put_if_absent` the request record with `first_seen_ms = now`, `start_generation` and no commit.
   - **Whenever the record exists, its fingerprint must match, with or without a `commit`.** If it doesn't, fail with `422 idempotency-key-reused` before running anything. A key reused with other arguments while the first request is still running is the same caller bug as one reused after it.
   - Created: this is the key's first attempt. Go to 2.
   - Exists with a `commit`: a previous attempt finished. **Return that commit**, marked as a replay.
   - Exists without a commit: a previous attempt started at `first_seen_ms`. It is still running, or it died before or after publishing. Go to 2, with the record's `first_seen_ms` and `start_generation`.
2. **Run** the operation as today. On **every attempt of the compare-and-swap loop**, after reading the head `H` and before publishing, check **the commits on `H`'s first-parent history made since the claim** for `ledge.request-key = key`. The walk goes back from `H` and stops at the first commit that is old by **both** measures: its generation is at most `start_generation`, **and** its time is before `first_seen_ms − 5 minutes`. If one is found, the earlier attempt published: stop, record it, and return it as a replay.
3. **Publish** with the key in the new commit's metadata.
4. **Record** the result: write the commit id into the request record (best effort; step 2 finds it anyway if this is lost).

*Why the check in step 2 is enough.* Two attempts with the same key can run at once (a client that timed out retries while the first is still running). Both check `H`, find nothing, and try to publish on `H`. Only one compare-and-swap succeeds. The other re-reads the head, checks the new commits, finds the key, and returns the winner's commit. Every publish is preceded by a check against exactly the head it publishes on, so no key lands twice.

*Why both measures.* An attempt publishes on top of a head read after the claim, so its commit has a higher generation than `start_generation`, whatever the clocks say. That alone makes clock skew harmless. The exception is a `reset --hard` that moves the branch back after the claim: the attempt's commit can then have a lower generation, and only the time finds it. Each measure covers the other's gap. Missing a commit takes a reset **and** a clock more than 5 minutes off.

*Why it's cheap.* The check walks only commits made since the key's first attempt, plus the last 5 minutes'. For a first attempt on a quiet branch, that's the head alone. For a retry seconds or minutes later, it's the commits made since: a handful, already in the commit cache. No index, and no scan over a fixed window.

*Order with design 0017.* The replay check runs **before** the expected-head check. A retried `commit_changes` whose first attempt landed returns its commit, instead of `head-moved`.

*Merges.* The check runs when the merge is prepared, and again in the batch publisher (design 0019), for the commits since the batch's base head. Two queued merges with the same key in one batch: the second gets the first's commit. The merge's own commit gets the key; with the queue, each merge already has its own commit.

*Combined commits (design 0018).* A staged `commit` replayed by key returns the commit that held its changes. If the first attempt was combined, the stored result is that commit.

**Limit: a combined commit that dies before step 4.** When A's staged changes (key A) are published by B's concurrent commit (key B), that commit carries only `ledge.request-key = B`. If A then dies before it records its result, its key is nowhere in history. A retry of A runs as new: it finds nothing staged and answers `no-changes`, or, if others have staged changes since, commits those under A's message. No change is lost or applied twice, but the replay isn't recognised. `commit_changes`, `merge` and `revert` don't have this window, since each publishes a commit of its own. The docs recommend them, or a branch per writer, where a retry must be exact.

### Staged writes (put, delete; F10)
`stage` writes the record under token `T`, then re-reads the branch. If `T` is no longer current, it writes the record again under the new token. That is the step that can apply a write twice.

Before writing again, the retry now checks whether its record was already committed:
- `put` uploads its data to a fresh random address, so its `Entry` (address included) is unique to this write.
- `stage` read the branch before its **first** attempt, so it knows the head at the start, `H₀`. A commit that published this record was made on top of `H₀`. So the retry walks the first-parent history from the current head **back to `H₀`**. This is causal: no clock is involved.
- The walk also stops at the first commit whose generation is at most `H₀`'s. A `reset --hard` can take `H₀` out of the branch's history, and the walk must not run to the root looking for it. (If the branch was reset, the write is staged again, as today.)
- If any commit on that walk has **exactly this entry** (address included) at the path, the write was committed: acknowledge, don't stage again.
- Otherwise stage again, as today. The record wasn't in the commit that published `T`, so writing it again loses nothing.

This costs one tree lookup per commit made during the write, which is usually none or one. It runs only on the rare validation failure.

**Limits:**
- `put_entry` takes an entry from the caller, whose address may not be unique. The check then compares the entry as given, and may treat another writer's identical entry as its own. That's harmless: the branch has that entry.
- `delete` has no entry to recognise: a tombstone is just `None`. A stalled delete can still be applied after a newer write. Keyed deletes aren't planned. The docs keep the limit for deletes, and say to use a branch per writer or `commit_changes`.

### Responses
- HTTP: a replay answers as the original did (`201` and the commit), plus the header `Idempotent-Replayed: true`.
- Rust: the result says it. `Committed` (design 0018) gets `replayed: bool`, and `merge` and `revert` return a new `MergeResult { id, replayed }` instead of a bare `CommitId`. Both structs are `#[non_exhaustive]`, so later fields aren't breaking. **These return types ship in 0.2.0,** with the other breaking changes (#360), and `replayed` is always `false` until this design is implemented. That can then happen in any 0.2.x, without another break.
- Python: the commit id as today. A replay is a success, and needs no warning.

### Garbage collection
Request records older than **7 days** (the retention window, configurable as `GcOptions::request_retention`) are deleted by `gc`. A retry later than that runs as a new request. The key in commit metadata stays, so `log` still shows it.

### Invariants
- A keyed operation publishes at most one commit per (branch, key), however many attempts run, concurrently or not, within the retention window (with the two exceptions in "Failure modes": a reset with skewed clocks, and a combined staged commit).
- A replay returns a commit that holds the request's changes, and fails only when the original attempt failed to publish or never ran.
- Requests without a key are unchanged. The storage format (`FORMAT = 1`) is unchanged.
- A staged `put` is applied once: its retry never writes a record a commit already published.

### Failure modes
| What fails | Effect |
| --- | --- |
| The claim (`put_if_absent`) errors | The request fails before doing anything; retrying is safe |
| The attempt dies after publishing, before recording | The next attempt's step 2 finds the commit by its metadata |
| The record is lost or deleted early (GC, by hand) | The key runs as new. The bounded check can't see further back than `first_seen_ms` of a new claim, so a retry after the record vanished may commit again. Same as without keys |
| Clocks differ between replicas | Harmless: `start_generation` finds the earlier attempt's commit |
| The branch is reset below `start_generation` between two attempts | The time finds the commit, unless the clocks are also more than 5 minutes apart. Then the retry may commit again |
| A combined commit's attempt dies before recording (design 0018) | The retry runs as new: usually `no-changes` (see "Combined commits") |
| The branch is reset past the commit | The record still names the commit, and the replay returns it, although it's no longer on the branch. The caller asked "did my request land", and it did |

## Tests
- core: a keyed `commit_changes` retried after it landed returns the same commit, and the branch has one commit. Two concurrent attempts with one key: one commit, both return it, across seeds, in debug and release. A replay after another writer changed the path doesn't overwrite (F3's reproduction). The same for staged `commit`, `merge` (including through the queue, two members with one key) and `revert`. A key reused with other arguments is `idempotency-key-reused`, both after the first request finished **and while it is still running**. A `commit_files` retry that uploads the same content to new addresses is a replay, not `idempotency-key-reused`. An attempt's commit is found with the publishing clock an hour off, and after a `reset --hard` below `start_generation`. A combined staged commit that dies before recording answers `no-changes`, and loses nothing. `ledge.request-key` in user metadata is refused. GC deletes old records.
- F10: `stalled_put.rs` flips. The stalled write is acknowledged without staging again, and the newer value stays, with the committers' clocks an hour off too. With the branch reset meanwhile, the walk stops at `H₀`'s generation.
- The conformance suite through both backends; the server (`Idempotency-Key`, `Idempotent-Replayed`, the `422`); Python (`idempotency_key=`).

## Alternatives considered
- **A scan over a fixed window** (the last N commits, or 24 h), the issue's first idea: costs a long walk on every keyed first attempt on a busy branch, and a cold cache makes it slow. Anchoring the check at the key's first-seen time makes a first attempt nearly free.
- **An index of keys alone** (`_ledge/requests/` written after publish): a crash between publish and index write leaves the key unrecorded, and the retry commits again. The metadata check covers that window.
- **A claim with a lease** (the first attempt owns the key; others wait or fail with `409 in-progress`, which the IETF draft recommends for a retry while the original request is still being processed): needs leases and expiry on an object store, because ledge can't tell an attempt that is still running from one that died. The check before publish makes concurrent attempts safe without them, so a retry never needs to fail. This is a deliberate difference from the draft's `SHOULD`.
- **Keys on staged writes** for F10: needs the key in `StagedRecord`, an evolvable but shared format, and every writer would have to send one. The exact-entry check fixes `put` without either. Deletes stay a documented limit.
- **Serving replays from a server cache** (by key, in memory): lost on restart, and not shared between replicas.

## Decisions (Gian, 2026-12-25, #347)

1. **Request records are kept 7 days.**
2. **`replayed` is in the Rust results and in the HTTP header.** 0.2.0 ships the return types, always `false`; this design fills them in later (#360).
3. **The F10 limit for `delete` stays documented;** no keys on staged writes.
4. **The metadata name is `ledge.request-key`.**
5. **A retry while the original runs is deduplicated,** not refused with `409`. No leases on the object store.

## Sources

No lakeFS sources. The rest follows the distributed-systems review (F3, F10; private), the decisions on #264, and ledge's own protocols (designs 0001, 0016–0019).

| Source | Accessed | What it informed |
| --- | --- | --- |
| <https://datatracker.ietf.org/doc/draft-ietf-httpapi-idempotency-key-header/> (IETF HTTP API working group, "The Idempotency-Key HTTP Header Field") | 2026-12-24 | The `Idempotency-Key` header name; the fingerprint and `422` for a key reused with a different payload; documenting an expiry policy; its `409` for a retry while the original runs, which this design deliberately doesn't use |

- [x] I did not consult lakeFS source code (any version) for this design.
