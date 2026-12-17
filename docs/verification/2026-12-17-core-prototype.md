# Findings: core data model prototype (2026-12-17)

Tests of [design note 0001](../design/0001-core-data-model.md). The prototype is in `crates/ledge-rs-core`; raw output is in [`2026-12-17-core-prototype/`](2026-12-17-core-prototype/).

**Machine:** i7-4790K (4C/8T), 14 GiB RAM, local SSD. **Object stores:** `object_store::InMemory`, and RustFS 1.0.7 (single node, local disk, over HTTP) for real S3 semantics. Absolute latencies on AWS S3 will be roughly 10–30× higher per request; request *counts* carry over directly.

## Summary

| # | Question | Answer |
| --- | --- | --- |
| E0 | Can refs live in the object store with CAS? | **Yes.** AWS documents it; RustFS passes all checks, including 32-writer races ([earlier record](2026-12-17-conditional-writes.md); the script was re-run today and passed). |
| E1 | Does a commit cost what it changes? | **Yes.** On 1M entries: 1 change writes 3 nodes; a new 10k-file partition writes 21 nodes (1.8 MiB). |
| E1 | Do content-defined boundaries matter? | **Very much.** 1 random insert: prolly 3 nodes vs fixed-size chunking **859 of ~1,950 leaves**. |
| E1 | History-independent? | **Yes.** Same root via 20 shuffled batches as via one build, at every parameter setting. A property test checks this over 200 seeds. |
| E2 | Does diff skip shared data? | **Yes.** Diff of 1 change on 1M entries: 18 GETs, 350 KiB read (cold cache). |
| E3 | Does write validation prevent lost writes? | **Yes, and it is necessary.** Validated: **0 of 128,000** acknowledged writes lost over 200 runs. Naive: **161 lost**, in 65 of 100 runs. |
| E3 | Do concurrent commits make progress? | **Only after a fix.** Fail-fast commits livelocked (1 commit per run with 3 committers). Rebase on conflict: 19–27 commits landed on `main` per run (100 runs), 0 errors. |
| E4 | Cost per operation (RustFS)? | put 4 requests (~2 ms); committed get 3 GETs (~1 ms); create branch 2 requests; merge of a 100-file run 7 requests (4 ms). |
| E5 | Many runs merging into `main` at once? | **All 32 of 32 landed**, all 1,600 files present; 163 CAS retries; slowest 1.6 s. Contention is O(n²). |
| E6 | Staging race over real HTTP? | **0 lost** in all configurations (8–32 writers, 1–3 committers). |
| E7 | Bulk commit: staged vs direct? | **Direct is ~65× faster at commit.** 20k files: 0.05 s / 40 requests vs 3.27 s / 20,061 requests. |

## What changed in the design because of these tests

1. **Commit rebase on publish conflict** (E3). The documented "first commit fails" behavior starves when commits are continuous. Ours now rebuilds on the new head with only its still-sealed tokens.
2. **Jittered exponential backoff for merges** (E5). Retries for 16 concurrent merges fell from 120 to 55–58, and 32 concurrent merges now succeed (the previous 16-attempt cap would have failed some).
3. **Immutable commit cache** (E4). Committed reads went from 3 GETs to 2, and a merge from 11 GETs to 4.
4. **`upload` + `commit_changes`** (E7). An atomic batch commit that bypasses staging; the run-branch pattern should use it.

## E1/E2: structural sharing and diff (1M entries, in-memory)

Keyspace: 40 tables × 250 date partitions × 100 Parquet files. `leaf_target=512, inner_target=128` (the default): 1,993 nodes, 158 MiB of metadata (166 B per entry, uncompressed).

| change | k | nodes written | KiB written | diff GETs (cold) | fixed-size: leaves rewritten |
| --- | --- | --- | --- | --- | --- |
| update random | 1 | 3 | 109 | 18 | 1 |
| update random | 100 | 111 | 16,238 | 222 | 99 |
| insert random | 1 | 3 | 78 | 18 | **859** |
| insert random | 100 | 112 | 15,527 | 223 | **1,937** |
| append new partition | 100 | 3 | 68 | 18 | 1,466 |
| append new partition | 10,000 | 21 | 1,792 | 36 | 1,778 |
| delete random | 100 | 111 | 16,109 | 222 | 1,946 |

Reading the table:
- **Random updates are inherently about 1 leaf each.** Changes scattered across the keyspace can't share leaves.
- **Appends** (a new partition, the typical pipeline write) are nearly free.
- **`leaf_target` trade-off** (full tables in the raw output). At 128, a random update costs ~46 KiB but a full scan needs 4× more GETs. At 2048, a random update costs ~460 KiB. 512 is a reasonable default; it is fixed per repository.
- **Metadata size.** 166 B per entry is mostly hex checksums and addresses. Compression (zstd) and binary checksums are easy wins later.

## E3: staging protocol under races (in-memory, 50 µs–3 ms random latency per request)

16 writers × 40 puts, with committers looping `commit` concurrently. Afterwards, every acknowledged path must be on `main`.

| protocol | committers | runs | acknowledged | lost | runs with loss |
| --- | --- | --- | --- | --- | --- |
| validated (design) | 1 | 100 | 64,000 | **0** | 0 |
| validated (design) | 3 | 100 | 64,000 | **0** | 0 |
| naive (no re-read) | 1 | 100 | 64,000 | **161** | 65 |

The naive run exists only to show the failure mode. It is gated behind a `#[doc(hidden)]` unsafe option.

## E4–E7: real S3 API (RustFS, local, over HTTP)

See the [raw output](2026-12-17-core-prototype/e4-e7-s3-rustfs.md) for all tables. Highlights:

| operation | p50 ms | GET | PUT | LIST |
| --- | --- | --- | --- | --- |
| put 1 KiB on branch | 2.4 | 2 | 2 | 0 |
| stat (staged) | 0.7 | 2 | 0 | 0 |
| get 1 KiB (committed) | 1.1 | 3 | 0 | 0 |
| create branch | 1.3 | 1 | 1 | 0 |
| commit 1,000 staged | 90 | 1,002 | 7 | 1 |
| commit 5,000 staged | 786 | 5,002 | 9 | 5 |
| merge 100-file run into main | 4.0 | 4 | 2 | 1 |

**Projection to AWS S3** (assuming ~15 ms per request and 64-way concurrency for fan-out): a put is about 60 ms (4 sequential requests), a merge about 100 ms, a direct commit of 20k entries about 1 s. A staged commit of 20k entries would take about 5 s, which is why `commit_changes` exists. These are estimates, not measurements.

## Decisions I need from you

1. **Accept ADR 0004** (metadata in object storage) and **ADR 0005** (RustFS instead of MinIO)? The evidence supports both.
2. **Accept ADR 0006**, a crate-scoped license exception: the S3 client pulls in Mozilla's root CA bundle, which is CDLA-Permissive-2.0 (a permissive *data* license). Without it, `cargo deny` fails as soon as S3 is enabled.
3. **Merge into a dirty destination:** refuse (current) or allow? The protocol supports both. I refused to be safe; lakeFS behavior should be checked black-box later.
4. **Clean-room clarification: the API reference.** docs.lakefs.io's rendered API reference is built in the browser from a `swagger.yml` hosted on the docs site, currently v1.89, which is under the BSL. Our policy forbids the *repository* copy but is silent on the docs-hosted one. I did **not** fetch it. Suggestion: allow only the docs-hosted spec of a version **before 1.87.0** (Apache-2.0), for milestone 3.
5. **Clean-room clarification: black-box runs.** Rule 6 forbids "unpacking" lakeFS, but the release archives must be unpacked to run the binary. Suggestion: allow extracting and running the official pre-1.87.0 binary or container, and forbid inspecting anything other than its network behavior.

## Not done / next steps

- ~~**Rust ↔ Python round trip**~~ **Done later the same day.** `ledgers.Repository` (PyO3) exposes the core with typed exceptions, and `tests/test_roundtrip_s3.py` writes from Python and reads from Rust, and the reverse, through RustFS. This runs in CI. A local, database-free store with CAS is still missing (`LocalFileSystem` has none; see the design note, limitation 5).
- **Demo:** rivers IO handler and `dagster-ledge`, using `upload` + `commit_changes` for runs.
- ~~**CI with RustFS**~~ **Done:** the `S3 integration (RustFS)` job starts the static binary (no Docker), re-verifies conditional writes, and runs the Rust S3 tests and the Python round trip on every push.
- **GC, staging compaction, ref expressions, revert/reset, node compression** (design note, "Known limitations").
