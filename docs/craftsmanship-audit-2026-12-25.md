# Craftsmanship audit (2026-12-25)

- **Date:** 2026-12-25
- **Baseline:** `main` at `e3ef9f1`, against the [2026-12-21 audit](craftsmanship-audit-2026-12-21.md) at `2436efca`
- **Companion:** [architecture review of the same day](architecture-review-2026-12-25.md)
- **Measured with:** line counts of `src/`, `mise run coverage` (`cargo llvm-cov`, the workspace with all features plus the lean CLI; Python not included), and the clippy configuration CI runs (`-D warnings`, pedantic)
- **Questions:** Is the code still idiomatic as it grows? What happened to the 2026-12-21 findings? What is new?

## 1. Scorecard

| Crate | Lines in `src/` (Dec 21 → now) | Largest file (now) | Line coverage | Grade (Dec 21 → now) | In one line |
| --- | ---: | --- | ---: | --- | --- |
| `ledge-rs-core` | ~6,200 → 10,124 | `repo/fsck.rs`, 706 | 89.2% (91.2% with #363–#365) | A− → **A** | The monolith is gone (`repo/` has 15 modules, `tree/` and `audit/` are modules), and the merge queue is some of the best concurrent code in the workspace. The audit writer's failure paths were the weak spot (AR-17, fixed in #364) |
| `ledge-rs-tables` | 475 → 1,363 | `lib.rs`, 527 | 89.4% | A → **A** | Grew a streaming reader and writer for Python DataFrames, with bounded memory. Still small, single-purpose and typed |
| `ledge-rs-server` | ~4,950 → 7,469 | `principals.rs`, 652 | 84.5% | B+ → **A−** | `api.rs` is split by resource (#312), and RC-10 and RC-11 are fixed. Routing is a careful, small module. Still `Json<Value>` responses (RC-06) |
| `ledge-rs-client` | 1,190 → 1,461 | `remote/repo.rs`, 515 | 86.4% | B → **B+** | Split by concern (#329). Token files are read with `tokio::fs` and cached. Responses are still parsed from `serde_json::Value` (RC-06's other half) |
| `ledge-rs-ui` | ~2,430 → 4,516 | `sql.rs`, 818 (a third tests) | 89.7% | B− → **A−** | `pages.rs` is split by page (#194), the SQL module has typed errors, storage errors fail the page, and every listing is bounded |
| `ledge-rs-cli` | 1,448 → 1,768 | `cli.rs` (clap types), 340 | 72.5% (77.3% with #366) | B → **B+** | Split by command group (#311), lean build (#150). Least covered: `ledge ui` and `audit` (#350 adds tests). Found a URL-parsing bug (fixed in #366) |
| `ledge-rs-py` + `ledgers` | 1,349 → 2,701 Rust | `rows.rs`, 273 | (Python only) | B → **B+** | PY-01–03 and PY-06 done. DataFrames in and out (#326) stream through bounded queues. The remaining gaps are PY-04, PY-05 and PY-07 (#195) |

The project roughly doubled in size, and the code got **better**, not worse. No file is over 820 lines; four were over 1,400. Library code has no `unwrap()` outside tests. Its 26 `#[allow(…)]` attributes are almost all casts in metrics, PyO3 keyword-argument counts or CLI flag structs, each with a reason.

## 2. The 2026-12-21 findings

| ID | Finding | Now |
| --- | --- | --- |
| RC-01 | Stale catalog handle | **Fixed** (#196) |
| RC-02 | UI diffs rendered storage errors as empty files | **Fixed** (#199) |
| RC-03 | Full-tree scan on Files, duplicate ref listings | **Fixed** (#205, `list_dir`, `Page::with_refs`) |
| RC-04 | OIDC refresh stampede | **Fixed** (#197) |
| RC-05 | Blocking token-file reads | **Fixed**: server (#197), client (`tokio::fs` and a TTL cache) |
| RC-06 | Untyped `json!` handlers and parallel OpenAPI structs | **Open** (#192 part 2): 25 handlers still return `Json<Value>`, and the client's `wire.rs` parses `Value`. #352 adds tests for malformed responses meanwhile |
| RC-07 | Five monolith files | **Fixed** (#193, #194, #311/#332, #312, #329/#333, #330/#335) |
| RC-08 | CLI Cargo features | **Fixed** (#150, #218) |
| RC-09 | Two cache namespaces per handle; `String` errors in SQL | **Fixed** (#193, #194) |
| RC-10 | Gauge drift on cancelled Argon2 waits | **Fixed** (#312, an RAII `Waiting` guard) |
| RC-11 | `429` response held across the backoff | **Fixed** (#312) |
| PY-01 | `to_pylist` through JSON | **Fixed** (#198), and made linear for dictionary columns (#284) |
| PY-02 | Exceptions without stdlib bases | **Fixed** (#198) |
| PY-03 | Serial `commit_files` | **Fixed** (#198) |
| PY-04 | Whole-buffer writes | **Half done:** tables stream (#326). `put(bytes)` and `fsspec` writes still buffer the whole object (`LedgeFile._upload_chunk`) (#195) |
| PY-05 | `diff()` drops entries; raw `time_ms` dicts | **Open** (#195) |
| PY-06 | Container protocols | **Fixed** (#198) |
| PY-07 | A run-branch context manager | **Open** (#195) |

## 3. What good looks like now (keep doing this)

1. **Concurrency code that reads like its design.** In `repo/publish.rs` and `repo/queue.rs`, every function names the design section it implements. Outcomes are explicit enums (`Outcome::Built | Failed`, `Attempt::Published | AllFailed | Lost`), not boolean flags. A cancelled caller is detected with `reply.is_closed()` and never published. A panic guard (`Running`) drops a broken publisher's queue, so the next merge starts a fresh one. The comments explain *why*: "A batch must not rely on the shared cache for its own unstored commits".
2. **Bounded memory by construction.** Writing a DataFrame encodes on a blocking thread into 1 MiB pieces, with at most four pieces queued for the upload (`dataframes/encode.rs`). Reading streams record batches. `TreeBatch` holds a commit's new nodes and flushes them in one round, and the cache learns a node only after its put succeeds.
3. **Tests that pin interleavings, not timings.** `collected_commits.rs` and now `merge_queue_faults.rs` pause one request at a chosen point and run the race deterministically. #345 proved F10 the same way. That is the right standard for every new protocol.
4. **Errors that mean something at the boundary.** `503 concurrent-update` promises that nothing ran, and the client retries only that (#339). Routing answers `502` when a forwarded merge may have landed. That is exactly why AR-19, where the queue breaks the contract, matters.

## 4. New findings

### RC-12 (`P3`): four fault-injecting test stores (#373)
`Gate` (`collected_commits.rs`), `SlowStore` (`slow_store/`), `Faults` (#363) and `Flaky` (#364) each re-implement the nine `ObjectStore` methods around `InMemory`, to pause or fail a request. They differ only in their rules. One support module, with composable rules (latency, pause the Nth matching put or get, fail applied or unapplied), would make the next concurrency test a few lines long. #363 and #364 deliberately didn't do this, to stay clear of #345, which is now merged.

### RC-13 (`P3`): an invariant comment that doesn't hold (#372)
`Routing::fixed` builds its HTTP client with `.expect("HTTP client")`, under a doc comment that says the build "can't happen" to fail with this crate's features. It fails when the system has no CA certificates, which plain-HTTP forwarding doesn't even need. A `# Panics` section that claims impossibility should be backed by a test or replaced by an error.

### RC-14 (`P2`): errors that aren't `Clone` are flattened to `Io` (part of #370)
`publish_batch` needs one error for several waiters, and `Error` isn't `Clone`, so it gives the first waiter the real error and the rest `Error::Io(std::io::Error::other(msg))`. `Io` means "the caller's upload stream failed" and maps to `400`. The message survives but the kind doesn't, and the kind is what the HTTP status, the CLI's exit code and the Python exception class are built from. Wherever one failure answers several callers, give them the same kind. Options are an `Arc`-wrapped source, or a `Clone` copy that keeps the variant and stringifies only the source.

### RC-15 (`P3`): the same check in two places (#371)
The server validates the merge-queue limits (`merge_queue_options` in `main.rs`) and the chart schema does too, but the core type that the limits configure doesn't. An embedded user can build a `MergeQueueOptions` that hangs every merge. Validation belongs with the type, and the server should call it.

### RC-16 (`P3`): the CLI's URL handling (fixed in #366)
`ledge access` derived the server from `--repo` by dropping the last `/` segment of the whole URL. So `http://host` became `http:/` and failed with `empty host`, instead of the intended "expected `<server URL>/<repository>`". `open.rs` and `audit.rs` parse the same shape on their own. A single helper, `split_repo_url(url) -> (server, repo)`, would remove the three copies. This is small, and worth doing with #192's client work.

## 5. Python: still "strong systems, incomplete idioms", but closer

The PyO3 boundary was already excellent: the Arrow PyCapsule interface, GIL release, and ranged `fsspec` reads pinned to a commit. Since then:
- the exceptions are stdlib-compatible;
- `to_pylist` is native and linear;
- `commit_files` is concurrent;
- `Catalog` is a mapping;
- DataFrames go in and out without `pyarrow` at build time.

What a Python user still trips on:
1. **Whole-object writes outside tables** (PY-04). `put(bytes)`, and `fs.open(..., "wb")` through `fsspec`, hold the whole object in memory. `write_table` doesn't, so the fix has a model to follow.
2. **Tuples that drop information** (PY-05). `diff()` and `uncommitted()` return `(path, kind)` and discard both entries the core already has.
3. **No `with repo.run_branch(...)`** (PY-07). The core workflow (branch, write, commit, merge or clean up) is still about 15 lines of boilerplate.

All three are in #195, and none is breaking if done additively (`detail=True`, new methods).

## 6. For the agent

- **New code:** a conditional write needs an answer to "applied but reported failed". Copy the merge queue's "look, don't assume" pattern (AR-17 is what happens otherwise).
- **Several waiters, one failure:** give them all the same error kind (RC-14).
- **Concurrency tests:** pause at a chosen request and assert; use the shared fault store once #373 lands.
- **Coverage:** the CLI (72.5%) and the server's `main.rs` (0%, only the e2e runs it) are the lowest. The second is acceptable; the first is #350's job.

## Attestation

- [x] I have not read lakeFS source code (any version) or used a lakeFS release while working on this audit, no lakeFS source was given to any AI tool used for it, and the clean-room wall was active in the agent harness I used.
