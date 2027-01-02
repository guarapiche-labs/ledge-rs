# Async Python API (`ledgers.aio`)

- **Status:** Draft, for review
- **Date:** 2027-01-02
- **Crates:** `ledge-rs-py`
- **Issue:** [#57](https://github.com/guarapiche-labs/ledge-rs/issues/57) (`v0.3 ecosystem and catalogs`). Assumes open PRs [#420](https://github.com/guarapiche-labs/ledge-rs/pull/420) (`#39`, staging compaction) and [#426](https://github.com/guarapiche-labs/ledge-rs/pull/426) (`#412`, `locations`, `scan_parquet`, `scan_duckdb`) land before implementation starts. (`0029` is reserved by [#422](https://github.com/guarapiche-labs/ledge-rs/pull/422).)

## Problem

Every method on `ledgers.Repository` and `ledgers.Catalog` is synchronous: in [`crates/ledge-rs-py/src/lib.rs`](https://github.com/guarapiche-labs/ledge-rs/blob/main/crates/ledge-rs-py/src/lib.rs), `block()` detaches the GIL and calls `tokio::runtime::Runtime::block_on(fut)` on a shared Tokio runtime.

That works well for scripts and multi-threaded jobs, but in `asyncio`-based orchestrators and services (FastAPI, Prefect, Dagster async sensors/assets, Temporal):

- Calling `repo.get(...)` or `repo.commit(...)` directly blocks the event-loop thread.
- Offloading calls via `asyncio.to_thread(...)` ties up OS worker threads for I/O that is already natively `async` on Tokio inside `ledge_rs_core::Repo`, `ledge_rs_client::RemoteRepository`, and `ledge_rs_core::Catalog`.

`v0.3` needs an `asyncio` API under `ledgers.aio` that awaits the underlying Rust futures directly without blocking event-loop threads or thread-pool workers.

## Design

### Module and class naming

The async API lives in `ledgers.aio` and exports explicit `Async*` class names so callers can import sync and async handles in the same module without shadowing:

- `AsyncRepository`
- `AsyncCatalog`
- `AsyncObjectWriter`
- `AsyncRunBranch`
- `AsyncListIter`
- `AsyncDiffIter`

```python
from ledgers.aio import AsyncCatalog, AsyncRepository

catalog = AsyncCatalog.connect("https://ledge.example.com")
repo = await catalog.repo("sales")

async with repo.run_branch("run-42", merge_into="main") as branch:
    await repo.put(branch, "out/part-0.parquet", data)
```

### Runtime bridge: `pyo3-async-runtimes` + thin Python `async def` wrappers

The Rust bridge uses [`pyo3-async-runtimes`](https://crates.io/crates/pyo3-async-runtimes) `0.30` with the `tokio-runtime` feature (Apache-2.0, already permitted by [`deny.toml`](https://github.com/guarapiche-labs/ledge-rs/blob/main/deny.toml), matching `ledge-rs-py`'s `pyo3 = "0.30"`), sharing one multi-threaded Tokio runtime.

In [`crates/ledge-rs-py/src/lib.rs`](https://github.com/guarapiche-labs/ledge-rs/blob/main/crates/ledge-rs-py/src/lib.rs), replace the private `static RT: OnceLock<tokio::runtime::Runtime>` with `pyo3_async_runtimes::tokio::init(builder)` during module initialization (tolerating repeated init cleanly), and delegate `runtime()` / `block()` to `pyo3_async_runtimes::tokio::get_runtime()`.

`pyo3_async_runtimes::tokio::future_into_py` returns an `asyncio.Future`, not a Python coroutine. Because `asyncio.create_task()` and `asyncio.TaskGroup.create_task()` reject raw `Future`s (`TypeError: a coroutine was expected`), the Rust layer exposes private `_aio` helpers and `ledgers/aio.py` wraps every public async method in a thin Python `async def`:

- `asyncio.create_task(repo.get(...))` and `TaskGroup.create_task(...)` (Python 3.11+) work natively.
- Work starts lazily when awaited, not eagerly on call.
- `inspect.iscoroutinefunction(...)` is `True`.
- `mkdocstrings`, IDEs, and static type checkers see native `async def` signatures.
- `pyo3-async-runtimes` handles `TaskLocals` / `contextvars` propagation and drops the underlying Tokio future when the Python `asyncio.Task` is cancelled.
- The GIL is never held across `.await`.

### Constructors, context managers, and sync↔async conversion

- **`AsyncRepository` constructors are `async def`:** `in_memory`, `local`, `s3`, `azure`, and `connect` all perform storage or network I/O (creating/reading `_ledge/repo.json` or calling `GET`/`POST /api/v1/repos`), so awaiting them keeps the event loop unblocked.
- **`AsyncCatalog` constructors are synchronous:** `in_memory`, `local`, `s3`, `azure`, and `connect` do no network or repo-metadata I/O (note: `local` calls `LocalStore::arc`, which creates the directory locally if missing), so catalogs can be created at module scope or app startup before an event loop is running (matching `httpx.AsyncClient`). Its I/O methods (`repos`, `repo`, `create_repo`, `delete_repo`) are `async def`. Sync-only container dunders (`__len__`, `__iter__`, `__contains__`, `__getitem__`) are omitted on `AsyncCatalog`.
- **Async context managers are returned synchronously (no `async with await`):**
  ```python
  async with repo.run_branch("run-42", merge_into="main") as branch:
      async with repo.open_write(branch, "out.bin") as writer:
          await writer.write(chunk)
  ```
  `AsyncRunBranch` creates the branch in `__aenter__` and commits, merges, or cleans up in `__aexit__`. If `__aenter__` is cancelled after `create_branch` succeeds on the server/store before `base_commit` is recorded, that branch remains uncleaned; similarly, a second cancellation during `__aexit__` cleanup aborts cleanup unless shielded (documented as best-effort).
  `AsyncObjectWriter` opens the bounded streaming upload channel and applies real async backpressure in `await writer.write(chunk)` without blocking the event loop (cloning `tx` and dropping any `std::sync::MutexGuard` before `.await`); `finish()`, `abort()`, and `close()` are `async def`. `abort()` sets `flags.aborted = true` and drops `tx` synchronously before awaiting the `JoinHandle`, so no partial object is staged even if `abort()` / `__aexit__` is cancelled.
- **Sync getters and `__repr__`:** Non-I/O properties (`default_branch`, `closed`, `AsyncRunBranch.{name, source, merge_into, commit_id, merge_commit_id}`) and `__repr__` remain synchronous.
- **Zero-cost handle conversion:** `Repository.to_async()` / `AsyncRepository.to_sync()` and `Catalog.to_async()` / `AsyncCatalog.to_sync()` share the underlying `Arc<dyn Repo>` (plus `RepoBackend` once [#426](https://github.com/guarapiche-labs/ledge-rs/pull/426) lands) / `CatalogInner` with no extra connection or metadata round trip.

### Method coverage

`AsyncRepository` and `AsyncCatalog` mirror the full sync API once `#420` (`#39`) and `#426` (`#412`) land, including `compact`, `locations`, `scan_parquet`, and `scan_duckdb`. Return types (`CommitInfo`, `ObjectStat`, `ListEntry`, `Change`, `Locations`, `LocatedFile`, `GcReport`, `FsckReport`, `SignatureReport`) and exception classes (`LedgeError` and its subclasses) are shared verbatim with the sync API.

- **Paginated iterators (`list_iter`, `diff_iter`, added in [#418](https://github.com/guarapiche-labs/ledge-rs/pull/418)):** Return `AsyncListIter` and `AsyncDiffIter` implementing `__aiter__` and `__anext__` with the exact sync signatures (`recursive`, `detail`, `page_size`) and item shapes (`str` / `ListEntry`, `(str, ChangeKind)` / `Change`). `AsyncDiffIter` resolves `left` and `right` once on the first page fetch; `AsyncListIter` fetches against the given ref (callers pass `await repo.resolve(ref)` to pin across pages, per [design 0023](0023-bounded-listings.md)). Each page fetch awaits on Tokio without holding the GIL; concurrent `__anext__` calls are serialized via `tokio::sync::Mutex` so pages are never duplicated or dropped.
- **File streaming (`put_file`):** Local `str` / `os.PathLike` paths open (preserving Python OS exceptions such as `FileNotFoundError`, `IsADirectoryError`, `PermissionError`) and stream off-thread via `tokio::fs` or `spawn_blocking`. Python `BinaryIO` file-like sources read chunks off the event-loop thread via `spawn_blocking` + `Python::attach` (assuming the `BinaryIO` object is safe to read from a worker thread; a blocked `read()` cannot be interrupted on cancellation, and `contextvars` are not active inside the callback unless explicitly run with `TaskLocals::context` / `Context.run`).
- **Tables (gated on Cargo feature `tables`) and direct reads:**
  - `await repo.diff_rows(...)` awaits `ledge_rs_tables::diff_rows` directly on Tokio.
  - `await repo.write_table(...)` (and table values passed to `put` / `commit_files`) imports the Arrow `PyCapsule` stream synchronously (zero-copy), runs encoding on Tokio's blocking pool (stopping when it next observes a closed channel on cancellation), and streams bytes into async `put_stream`. `TypeCoercionWarning` emitted via `dataframes::plan` should account for the extra `ledgers/aio.py` frame so `stacklevel` points at user code.
  - `reader = await repo.read_table(...)` opens the table asynchronously (footer/header fetch) and returns `TableReader`. Consuming `TableReader` into Polars/PyArrow/DuckDB remains synchronous (see failure modes below).
  - `lf = await repo.scan_parquet(...)` resolves targets and `locations` asynchronously and returns a lazy `polars.LazyFrame` composable with `await lf.collect_async()`. On the fallback `register_io_source` path, Polars executes the IO plugin synchronously inside its engine thread pool.
  - `rel = await repo.scan_duckdb(...)` resolves targets and `locations` asynchronously and returns a `duckdb.DuckDBPyRelation`.
  - When `ledge-rs-py` is built with `--no-default-features` (no `tables`), `AsyncRepository`, `ledgers/aio.py`, and `test_aio_parity.py` omit `write_table`, `read_table`, `diff_rows`, `scan_parquet`, and `scan_duckdb` consistently.

### Sync/async parity enforcement

A single Python `abc.ABC` cannot cleanly represent both sync and async signatures (`def get(...) -> bytes | None` vs `async def get(...) -> bytes | None`, which returns a `Coroutine[...]`), and frozen PyO3 `#[pyclass]` extension types cannot inherit from a Python `abc.ABC`.

Instead, parity is enforced by a mandatory CI test (`crates/ledge-rs-py/tests/test_aio_parity.py`) using `inspect.signature` — matching the pattern of `test_stub_docs.py`:

- Compares the public method and property sets of `Repository` vs `AsyncRepository`, `Catalog` vs `AsyncCatalog`, `ObjectWriter` vs `AsyncObjectWriter`, and `RunBranch` vs `AsyncRunBranch` against a small explicit allowlist (sync-only `Catalog` container dunders, `to_async` / `to_sync`, `__enter__`/`__exit__` vs `__aenter__`/`__aexit__`).
- Handles `@staticmethod` constructors (async on `AsyncRepository`, sync on `AsyncCatalog`), `@property` getters, `tables`-feature gating, and Rust raw-identifier names such as `r#move` (`move`).
- Asserts identical parameter names, defaults, and keyword-only boundaries.
- Asserts every async I/O method satisfies `inspect.iscoroutinefunction(...)`.

Adding a method to `Repository` or `Catalog` fails CI until `AsyncRepository` or `AsyncCatalog` mirrors it. Note that `sync_stub_docs.py` syncs Rust docstrings only into `_ledgers.pyi`; `ledgers/aio.py` carries native Python docstrings directly (read by `mkdocstrings` and checked by `docs/python/api.md` tests).

### Cancellation and failure modes

| Case | Behavior |
| --- | --- |
| Read-only task cancelled (`get`, `list`, `stat`, `log`, `locations`, `diff_rows`) | `pyo3-async-runtimes` drops the Tokio future, aborting in-flight HTTP or object-store I/O at the next `.await` point. |
| Mutating task cancelled (`put`, `commit`, `merge`, `delete`, `gc`, `compact`) | Cancelling stops waiting in Python, but a request already sent to `ledge-server` or a storage CAS may still commit. Detached `spawn_blocking` threads (`put_file`, `write_table` encoding) cannot be interrupted mid-call and stop when they next observe a closed channel. Documented explicitly; idempotency keys ([design 0021](0021-idempotency-keys.md)) address safe retries. |
| `CancelledError` inside `async with repo.run_branch(...)` | Follows the same safety invariant as sync `RunBranch`: deletes the branch when `delete_on_error=True` **only if no commits were made on it**; committed work is preserved. A second cancellation while awaiting cleanup can abort cleanup (best-effort). |
| Event loop closes while a Tokio task finishes or cancels | Upstream `pyo3-async-runtimes` handles normal loop teardown, though [`PyO3/pyo3-async-runtimes#90`](https://github.com/PyO3/pyo3-async-runtimes/issues/90) documents a race calling a closed loop during cancellation. Implementation will add a regression test for this path and guard or pin a fixed release if reproduced. |
| Async method called with no running event loop | Calling the public `async def` returns a coroutine lazily; `RuntimeError` is raised from `asyncio.get_running_loop()` when that coroutine is awaited or scheduled without a running `asyncio` loop (unawaited coroutines emit Python's `RuntimeWarning`). Calling private `_aio` helpers directly fails immediately. |
| Synchronous Arrow stream consumption | `TableReader` consumption (e.g. `pl.DataFrame(reader)`) runs synchronously. For fully async Parquet pipelines, prefer `lf = await repo.scan_parquet(...)` followed by `await lf.collect_async()`. |

### Non-goals for v1

- `fsspec` `AsyncFileSystem` support (follow-up building on [design 0010](0010-fsspec.md)).
- `trio`-native runtime adapters (v1 targets stdlib `asyncio`, which `anyio` uses by default).

### Tests planned for implementation

- Event-loop responsiveness test: a heartbeat coroutine ticks continuously while concurrent large or latency-injected reads/writes are awaited.
- `asyncio.create_task` test, plus `asyncio.TaskGroup` test (skipped on Python 3.10 since `TaskGroup` requires 3.11+).
- Cancellation tests: aborting an in-flight read, raising `CancelledError` inside `AsyncRunBranch` both before and after a commit, and loop-shutdown completion/cancellation race test.
- `test_aio_parity.py`: signature, property, and coroutine-function parity across `Repository`/`AsyncRepository`, `Catalog`/`AsyncCatalog`, `ObjectWriter`/`AsyncObjectWriter`, and `RunBranch`/`AsyncRunBranch`.
- Backend matrix: embedded (`in_memory`, `local`, `s3`) and remote `ledge-server`.
- `to_async()` / `to_sync()` zero-cost handle conversion round-trips.
- Concurrent `__anext__` calls on `AsyncListIter` and `AsyncDiffIter`.

## Alternatives considered

- **Hand-rolled Tokio → `asyncio.Future` bridge (~70 lines of Rust):** Adds zero crate dependencies, but duplicates `TaskLocals`, `contextvars`, cancellation, and event-loop lifecycle logic that `pyo3-async-runtimes 0.30.0` already maintains under Apache-2.0.
- **PyO3 `experimental-async` (`async fn` directly on `#[pymethods]`):** Still experimental/unstable, imposes strict `'static` parameter bounds, and does not integrate directly with Tokio's reactor without extra glue.
- **Pure-Python `asyncio.to_thread` wrapper over sync `Repository`:** Ties up OS thread-pool workers for every concurrent I/O call, defeating #57's goal.
- **`ledgers.aio.Repository` / `ledgers.aio.Catalog` naming:** Shorter when qualified as `aio.Repository`, but causes name shadowing when sync and async handles are imported in the same module.
- **Shared Python `abc.ABC` for sync and async:** Incompatible return/coroutine signatures in Python typing, and frozen PyO3 `#[pyclass]` types cannot subclass `abc.ABC`. Replaced by the CI signature-parity test.

## Open questions (for Gian)

1. **Naming:** Confirm `AsyncRepository` / `AsyncCatalog` under `ledgers.aio` (versus `aio.Repository` / `aio.Catalog`).
2. **Bridge crate:** Confirm adding `pyo3-async-runtimes = "0.30"` (`tokio-runtime`, Apache-2.0) versus maintaining a small in-tree Tokio → `asyncio.Future` bridge.
3. **Structural typing:** Should `ledgers.aio` also export optional `typing.Protocol`s for mocking/dependency injection, or keep concrete classes plus `test_aio_parity.py` only?
4. **Conversion helpers:** Confirm `to_async()` / `to_sync()` on `Repository` and `Catalog`.
5. **Sequencing:** Confirm waiting for [#420](https://github.com/guarapiche-labs/ledge-rs/pull/420) and [#426](https://github.com/guarapiche-labs/ledge-rs/pull/426) to merge before implementing `#57` so `AsyncRepository` covers `compact`, `locations`, `scan_parquet`, and `scan_duckdb` from day one.

## Sources

No lakeFS material is involved.

| Source | Accessed | What it informed |
| --- | --- | --- |
| [`pyo3-async-runtimes` 0.30.0 (crates.io)](https://crates.io/crates/pyo3-async-runtimes) and [docs.rs](https://docs.rs/pyo3-async-runtimes/0.30.0/pyo3_async_runtimes/) | 2027-01-02 | `pyo3 0.30` compatibility, `tokio-runtime` feature, Apache-2.0 license, `future_into_py`, `TaskLocals`, cancellation |
| [PyO3 user guide (`0.30`)](https://pyo3.rs/) | 2027-01-02 | Native `experimental-async` limitations (`'static` bounds, experimental status) |
| [Python `asyncio` documentation](https://docs.python.org/3/library/asyncio.html) | 2027-01-02 | `create_task` / `TaskGroup` requiring coroutines rather than raw `Future`s, `get_running_loop` |
| Designs [0010](0010-fsspec.md), [0021](0021-idempotency-keys.md), [0023](0023-bounded-listings.md), [0026](0026-staging-compaction.md), [0028](0028-direct-reads.md) | 2027-01-02 | Existing Python API conventions, idempotency caveats, paginated listings, compaction, direct reads |

- [x] I did not consult lakeFS source code (any version) for this design.
