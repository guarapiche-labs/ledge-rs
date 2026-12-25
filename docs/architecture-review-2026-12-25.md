# Architecture review (2026-12-25)

- **Date:** 2026-12-25
- **Baseline:** `main` at `e3ef9f1`. That is 85 commits after the [2026-12-21 review](architecture-review-2026-12-21.md) (`2436efca`) and 44 after the [pre-release audit](audit-2026-12-23.md) (`134c373`). The open pull requests were read too, where they change the picture.
- **Companion:** [craftsmanship audit of the same day](craftsmanship-audit-2026-12-25.md).
- **Mode:** read-only (Architect). The findings are filed as issues. The one bug found by this session's tests is fixed in its own PR (#364).
- **Questions:** What changed in the architecture since the last review? How far along are the earlier findings? What is new, and what should come next?

## 1. Summary

The last four days added the biggest change to the write path since the core prototype: the **merge queue** (design 0019) and **routing between replicas**. Both are built the way the project builds concurrency, with a design first, a slow test store, deterministic interleavings, seeded stress, and a load test. One replica now takes about 460 merges/s into one branch in bursts (it plateaued at 50–57 before). Two replicas with routing match one replica. Two without routing showed a starvation tail of up to 11 s, which is why routing exists.

**Every finding of the 2026-12-21 review and the pre-release audit is closed or has an owner,** except the two that were always v0.2 work (AR-07 streaming listings, AR-16 per-replica audit heads). The distributed-systems review (F1–F10) is half done:
- F1 and F6 are fixed;
- F2 and F5 are implemented, waiting for 0.2.0;
- F3 and F10 have a design in review (0021);
- F7 waits for a decision;
- F4, F8 and F9 are documented limits.

New this time:
- **one medium bug, found by this session's coverage tests and fixed in review:** the audit writer could duplicate a batch, or stop its stream for good, after one failed write (AR-17, #362, #364);
- **one measured weakness:** without routing, merge publishers starve each other (AR-18, #368);
- **one error-contract bug in the merge queue** (AR-19) and **two low-severity robustness gaps** (AR-20, AR-21);
- **one process finding:** the open pull requests have outgrown the wave discipline (WF-05).

The macro-architecture is unchanged and still sound. There is no database, the pods are stateless, the trees are history-independent Prolly trees, compare-and-swap on object storage is the only coordination, and the storage format is frozen.

## 2. Progress on earlier findings

### The 2026-12-19 and 2026-12-21 reviews

| ID | Finding | 2026-12-21 | Now |
| --- | --- | --- | --- |
| AR-06 | Hot-branch merge contention | Todo (v0.2) | **Done.** Design 0019 (#323); queue and batches (#327, #334, #338); flags, metrics, alert (#337); client retry (#339); routing (#340). Measured on [one replica](verification/2026-12-24-merge-queue-local.md) and, in #369, on two |
| AR-07 | Streaming `Store` lists, paginated `list`/`diff` | Todo (v0.2) | Design 0023 in review (#358) |
| AR-08 | `object_store` adapter (#55), ranged Parquet in the UI (#51) | Moved to v0.2 | Open. A contributor's #55 is waiting for changes (#331) |
| AR-09 | Lean CLI build | In review | **Done** (#150) |
| AR-11 | Stale catalog handle after delete and recreate | Fixed (#196) | Still sound (pre-release audit). The `has_node` caveat for node GC is recorded on #37 |
| AR-12 | OIDC refresh stampede | Fixed (#197) | Still sound |
| AR-13 | Python API before the freeze | Fixed (#198) | Still sound; PyPI has 0.1.0 and 0.1.1 |
| AR-14 | UI storage cost and swallowed errors | Fixed (#199, #205) | Done, and the repository list is paged too (#346) |
| AR-15 | Chart-only PRs rebuild the image | In review | **Done** (#204) |
| AR-16 | `streams.json` contention in sync mode | v0.2 | Open (#191). AR-17 below makes the writer's failure paths sound first |
| DR-02 | Zero-copy import: verify versioned reads first | Design updated | Open (#100) |
| DR-03 | `ledge login`: dedicated client id | Design updated | Open (#44), design 0013 still a draft |

### The pre-release audit (2026-12-23)

| ID | Finding | Now |
| --- | --- | --- |
| A-01 | UI diffs could stall a replica | **Fixed** (#282) |
| A-02 | The failed-auth limit locked out valid clients | **Fixed** (#283) |
| A-03 | `to_pylist` quadratic on dictionary columns | **Fixed** (#284) |
| A-04 | Actions pinned to tags | **Fixed** (#285), enforced by `tools/workflows/pins.py` |
| A-06 | Repository list: 3 sequential requests per repository | **Fixed** (#346, merged today) |
| A-07 | GC re-walks unretired unreachable commits | Part of #269 (GC checkpoints), waiting for Gian |

### The distributed-systems review (F1–F10)

| ID | Finding | Now |
| --- | --- | --- |
| F1 | A branch could point to deleted data | **Fixed** (#280, design 0016). This session's #363 pins the narrow window that design 0016 accepts |
| F2 | `commit_changes` lost updates | Implemented: required expected head (#341), **breaking, waits for 0.2.0** (#360) |
| F3 | A retried write can undo a newer one | Design 0021 (idempotency keys) in review (#347) |
| F4 | Merges don't detect stale reads | Documented in `docs/consistency.md` (#263). No issue; not planned |
| F5 | Overlapping commits lose a message | Implemented: combined commits reported and counted (#343), **breaking, waits for 0.2.0** |
| F6 | A busy branch starves clients | **Fixed for merges** by the queue and routing (#135). AR-18 is what remains without routing |
| F7 | GC re-reads all history, never deletes commits or nodes | #269 waits for Gian's decision; #37 and #38 follow |
| F8 | Cross-region failover | Single-region for now (Gian, #264) |
| F9 | Audit events lost in a crash | Documented (5 s window) |
| F10 | A stalled put applied twice | **Reproduced** deterministically (#345, merged). The fix is in design 0021 |

## 3. What changed in the architecture

1. **The merge queue (design 0019).** Merges are prepared concurrently by their callers, then queued per branch and process. One publisher task per busy branch rebases each queued merge onto the running head in memory, one commit per merge, stores every new node and commit in one concurrent round, and moves the branch with one compare-and-swap.
   - **Strong:** failures stay with their own merge. A batch whose source GC collected is backed out and re-queued (design 0016 composes cleanly with it). An ambiguous compare-and-swap is checked, never assumed. A batch doesn't depend on the bounded cache for its own unstored commits (a bug the load test found and #334 fixed). The queue's invariant, "each batched merge has exactly the tree a lone merge would", is tested across random seeds.
   - **Where it is thin:** see AR-18 to AR-20.
2. **`TreeBatch` (#327, #338).** Tree changes are built in an in-memory overlay and flushed in one round of writes, and nodes are remembered in the cache only after their put succeeds. This removed the per-level round trips that dominated commit latency on S3. It keeps AR-11's invariant: a cached node is a stored node.
3. **Routing (#340).** Rendezvous hashing over a headless Service's addresses chooses each branch's owner. A replica that isn't the owner forwards the raw request, and the owner authenticates it again, so there is no trust between replicas and no shared secret. A hop marker prevents loops. An unreachable owner means the merge is handled locally; a failure after sending is a `502` that promises nothing. This is a clean design: routing is an optimization, never needed for correctness.
4. **Modularity.** Every file over 1,100 lines in the last review was split: `repo.rs` (#193), `pages.rs` (#194), the CLI's `main.rs` (#311, #332), the client's `lib.rs` (#329, #333), `audit.rs` (#330, #335) and `api.rs` (#312). The largest file is now 818 lines (the UI's SQL module, a third of it tests); it was 1,917. Agents' PRs conflict far less, which was the point.
5. **Coverage is measured (#316, #344).** The workspace is at 86.8% of lines (core 89.2%, server 84.5%, CLI 72.5%). This session's wave (#363–#366) takes core to 91.2% and the CLI to 77.3%, and it found AR-17.

## 4. New findings

| ID | Severity | Area | Finding | Issue | Target |
| --- | --- | --- | --- | --- | --- |
| AR-17 | **Medium** | Core, audit | A failed audit flush could write a batch's events twice (manifest update failed), or stop the replica's stream for good (batch put applied but reported failed): no event stored again, an unbounded buffer, no manifest | #362, **fixed in #364** | v0.2, P2 |
| AR-18 | Medium | Core, merge queue | Without routing, one publisher starves another: p99 up to 10.9 s under sustained merges, 232 batches against 5 | #368 | v0.2, P3 |
| AR-19 | Medium | Core, merge queue | The queue's failure answers over-promise or mislabel. A batch that gave up answers all but its first member `400 bad-request-body`, even when every CAS just lost. A panicked publisher answers `503 concurrent-update` ("nothing ran", which the client retries). A landed but unverified CAS answers `nothing-to-merge` | #370 | v0.2, P2 |
| AR-20 | Low | Core API | `MergeQueueOptions` with `batch_max_merges = 0` leaves every merge into a branch waiting forever; only the server validates its limits | #371 | v0.2, P3 |
| AR-21 | Low | Server | With routing on, the server panics at startup when the system has no CA certificates (not in the released image) | #372 | v0.2, P3 |
| WF-05 | Process | Workflow | 22 open pull requests (20 from the agent in two days) against WF-03's 2–4 per wave | — | Now |
| WF-06 | Process | Release | The release PR's CI needs a maintainer's approval to run | — | Now |

### AR-17: the audit writer's failure paths (Medium, fixed in review)
The storage audit sink is the authoritative record of who changed the lake (design 0012). Its writer seals a batch, creates it with a create-only put, then updates the MAC-sealed manifest with compare-and-swap. Before #364, any failure put the batch's events back in the buffer:
- **The manifest update failed after the batch was stored.** The events were written again under the next sequence number, and `ledge audit verify` reported a clean log with every event twice.
- **The batch's put was applied but reported as failed** (the lost-response case #270 covers for refs). The chain didn't advance, so every later flush hit the same key and failed with `corrupt`. No event reached storage again until a restart, the buffer grew with every request, and `streams.json` was never written.

#364 keeps a sealed batch whose put failed and retries it byte for byte. A key that holds exactly those bytes is the earlier attempt landing. A stored batch is never re-queued, and a missed head is recorded on the next flush. This is the same "look, don't assume" rule the merge queue applies to its compare-and-swap. The audit writer is the one storage writer that hadn't adopted it. Worth checking whenever a new writer is added: **every conditional write needs an answer to "what if it was applied but I got an error?"**

### AR-18: publishers starve each other without routing (Medium)
Two replicas without routing, measured in #369: under continuous merges into one branch, one replica published almost every batch. The other's merges waited up to 10.9 s while the median stayed at 0.1–0.3 s. The likely cause is that the winner keeps the head it published and goes straight to its next batch, while the loser backs off (up to 500 ms) and re-reads the branch before every attempt. Routing removes it for replicas, and the chart enables routing. But the same race applies during rollouts, to several processes merging into one branch without a server (Python jobs, CLI scripts on the store), and wherever `--peers` is unset. #368 proposes reproducing it on the S3-like test store first, then making a losing publisher fairer: a shorter backoff for an in-memory rebase, the winner yielding a turn, or priority by age.

### AR-19: the merge queue's failure answers (Medium)
The error kind is part of the contract. `503 concurrent-update` promises that nothing ran, and #339's client retries on that promise. A `400` says the request was malformed and shouldn't be retried. Three paths get this wrong:
- **A batch that gives up.** `Error` isn't `Clone`, so when all 64 attempts fail, the first member gets the real error and every other member an `Error::Io` with its message. The server maps `Io` to `400 bad-request-body` ("reading upload stream: …"). That happens even when every attempt just lost the compare-and-swap, which is exactly the contention case AR-18 produces without routing. The client then neither retries nor reports the right cause.
- **A panicked publisher.** `enqueue` maps the dropped reply to `ConcurrentUpdate`, although the batch may have landed.
- **An ambiguous CAS whose check also failed.** The retry answers `nothing-to-merge` for merges that are on the branch.

None of these loses data. The fix is to give every member the same kind (`ConcurrentUpdate` only when nothing ran, otherwise a storage error), and to answer a dropped reply like routing's failed-after-send (`502`, promises nothing). The third path can wait for design 0021's idempotency keys.

### AR-20, AR-21 (Low)
- **AR-20.** Server flags and chart schema refuse zero limits, but the public core type accepts them. With `batch_max_merges = 0`, `take_batch` never takes anything, and callers wait forever. The core should validate its own options.
- **AR-21.** The forwarding client is built with `.expect(…)` and a comment saying it can't fail. It does fail without system CA roots, which plain-HTTP forwarding doesn't need. A startup panic in a minimal image isn't a vulnerability, but the comment states an invariant that doesn't hold.

### WF-05: the pull-request queue
WF-03 (2026-12-19) replaced 20-PR bursts with waves of 2–4. Today there are 22 open PRs, 20 of them from the agent in two days (session 12's 14, this session's 6), plus a contributor's. They don't conflict: they are mostly test-only, each in its own file, and every one applies cleanly on today's `main`, checked before this review. But the bottleneck has moved from merge conflicts to **review**. Two breaking PRs and three designs sit among a dozen test PRs, and the session logs' "merge order suggestion" has become a necessary artefact rather than a convenience.

Recommendation:
- Cap open agent PRs at about 8, counting designs.
- Fold same-crate test-only coverage work into one PR per crate per wave. #351–#353, #357, #363–#365 could have been two PRs.
- Keep breaking changes in a visibly separate lane. #360's checklist already does that.

### WF-06: the release PR's CI
The release PR (#325) was closed and reopened to run CI (`docs/releasing.md`, setup step 5). Its runs now show **"action required"**: GitHub waits for a maintainer to approve workflows on a pull request created by `github-actions`. `docs/releasing.md` should say so (approve, then wait for green, then merge). Alternatively, release-please could open the PR with the App token so CI runs without approval.

## 5. Risks ahead (v0.2)

1. **Node and commit GC (#37) and `has_node` write-skipping.** Still the sharpest edge in the core. `Io::write` skips a put when the node is in the cache, which is sound only while stored nodes are never deleted. Node GC must change that rule (namespace bump after GC, or skip only within one batch) in the same PR. The caveat is on #37.
2. **F3 and F10 in practice.** #345 proved that a stalled put can be applied after a newer write. Until design 0021 lands, a retrying client can undo a newer staged write. `docs/consistency.md` says so. This deserves priority right after 0.2.0's breaking pair.
3. **Bounded memory (AR-07).** `gc` and `fsck` still list whole prefixes into memory. Design 0023 is ready for review. On a lake of 10M objects this is the next pod OOM, and it matters before the first large user.
4. **The 0.2.0 cut.** #341 and #343 both change `commit`/`commit_changes` and touch the same files in four crates. #360 orders them. Merge them back to back, with nothing else in between, so only one rebase is needed.
5. **Audit at scale (AR-16).** With AR-17 fixed, the remaining audit risk is `streams.json` contention in sync mode with many replicas (#191). It is low until someone runs `audit.storage.sync=true` at scale.

## 6. Recommended order

1. **Merge the queued, reviewed work.** First the test and fix PRs (#350–#357, #363–#366), then the design index (#367) and the load-test note (#369). Then release 0.1.2 (#325), after approving its CI (WF-06).
2. **0.2.0:** #341 then #343, back to back (#360).
3. **Designs:** 0021 (idempotency, F3/F10) first, because it closes the last high finding of the distributed-systems review. Then 0023 (bounded listings) and 0022 (ahead/behind).
4. **Small fixes,** one PR each, any order: #370, #371, #372; #368 after its reproduction; #373 after #363 and #364 merge.
5. **Decisions waiting on Gian:** #269 (GC checkpoints, which unblock #37/#38), #331 (the contributor's adapter, which blocks delta-rs #271), #359 (the wall lock's `sed` false positive).

## Attestation

- [x] I have not read lakeFS source code (any version) or used a lakeFS release while working on this review, no lakeFS source was given to any AI tool used for it, and the clean-room wall was active in the agent harness I used.
