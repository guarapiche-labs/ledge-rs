# Rust & Python Code Quality and Craftsmanship Audit

- **Date:** 2026-12-21
- **Baseline:** `main` at `2436efca` (21,279 lines of Rust across 7 workspace crates + `python/ledgers/`)
- **Companion:** `docs/architecture-review-2026-12-21.md` (architectural status & revised `v0.1` execution plan)
- **Questions Answered:**
  1. Is the Rust codebase idiomatic?
  2. Where are the concrete examples of low craftsmanship, shortcuts, or subtle bugs?
  3. Is the Python layer (`crates/ledge-rs-py` and `python/ledgers/`) genuinely Pythonic?
  4. What exact instructions should the planning/execution agent follow to remediate them?

---

## 1. Executive Scorecard

| Crate / Surface | LOC (`src/`) | Idiomaticity & Craftsmanship Grade | Summary Verdict |
| --- | --- | --- | --- |
| `ledge-rs-core` | ~6,200 | **A−** | Exemplary domain modeling, Prolly tree & CAS protocols, `#![forbid(unsafe_code)]`, and `FORMAT = 1` golden tests. Held back by a `1,716`-line `repo.rs` monolith and a subtle stale-handle bug in `Catalog::get` (`RC-01`). |
| `ledge-rs-tables` | 475 | **A** | Cleanest crate in the workspace: small, single-purpose, idiomatic `thiserror` error enum, Arrow row-format multiset diffing without SQL engine bloat. |
| `ledge-rs-server` | ~4,950 | **B+** | Strong security primitives (constant-time `blake3::Hash` MAC checks, `Zeroizing` key material, exhaustive RBAC route matrix in `tests/access.rs`). Dragged down by a `1,917`-line untyped-`json!` `api.rs` (`RC-02`, `RC-03`) and an OIDC refresh stampede (`RC-04`). |
| `ledge-rs-client` | 1,190 | **B** | Clean `Repo` conformance parity and streaming retry logic, but relies on manual `serde_json::Value` plumbing, substring error heuristics, and synchronous `std::fs` token reads inside async paths (`RC-05`, `RC-09`). |
| `ledge-rs-ui` | ~2,430 | **B−** | Clean zero-JS SSR philosophy and `sqlparser` AST safety (`#162`), but `pages.rs` (`1,762` lines) mixes routing, storage traversal, and HTML templates, calls recursive `Repo::list` on `/tree`, duplicates `branches()`/`tags()` `LIST`s, and silently swallows storage errors as empty files (`RC-06`, `RC-07`). |
| `ledge-rs-cli` | 1,448 | **B** | Good UX and constant-memory streaming (`put`/`cat`), but lives in a single `1,448`-line `main.rs`, has mismatched `object_store` Cargo features, and compiles DataFusion unconditionally (`RC-08`). |
| `ledge-rs-py` + `python/ledgers/` | 1,349 + 450 Py | **B** | Brilliant Arrow `PyCapsule` (`__arrow_c_stream__`) integration, GIL release (`py.detach`), and commit-pinned ranged `fsspec` reads, **undermined by several un-Pythonic shortcuts** (`json.loads` in `Rows.to_pylist()`, non-stdlib exception bases, serial `commit_files` loop, whole-buffer writes, incomplete container protocols & missing context managers; `PY-01`–`PY-07`). |

---

## 2. Is the Rust Code Idiomatic?

### Where the Rust Code Excels (High Craftsmanship)

1. **Strict Compiler & Lint Hygiene:** Rust Edition 2024 across the workspace, `#![forbid(unsafe_code)]` in every pure-Rust crate (with `unsafe` confined solely to PyO3 macro glue in `ledge-rs-py`), and `clippy::all` + `clippy::pedantic` enforced at `-D warnings`.
2. **Type-Safe Content Addressing & Cryptographic Hygiene:**
   - `CommitId` and `TreeId` (`crates/ledge-rs-core/src/id.rs`) wrap `[u8; 32]` digests with validated hex parsing rather than passing raw `String`s through core internals.
   - `Integrity::check` (`crates/ledge-rs-server/src/integrity.rs:95-110`) and `AuditKey::verify` (`crates/ledge-rs-core/src/audit.rs:146-156`) compare MACs via `blake3::Hash` equality (constant-time) and bind every MAC to `storage_location + "\n" + canonical_body` to defeat cross-key replay.
   - Private signing key exports use `zeroize::Zeroizing` (`crates/ledge-rs-core/src/signing.rs`), and `TrustedKeys::from_pem_bundle` actively rejects PEM bundles containing `PRIVATE KEY` blocks (`signing.rs:223`).
3. **Explicit Context Over Hidden Ambient State:**
   - `Repository` separates shared immutable state (`Arc<Inner>`) from lightweight per-request attribution (`Arc<Identity>` with `with_identity` and `with_context`), avoiding Tokio `task_local!` footguns across spawned tasks.
4. **Structural Verification Tests:**
   - `crates/ledge-rs-server/tests/access.rs` parses `api.rs` to fail the build if a route is added without an RBAC authorization test row.
   - `crates/ledge-rs-server/tests/openapi.rs` deserializes live HTTP responses into `#[serde(deny_unknown_fields)]` schema types so OpenAPI docs cannot drift from wire JSON.
   - `crates/ledge-rs-core/src/format_v1.rs` verifies both read compatibility and byte-identical re-encoding of a checked-in `FORMAT = 1` golden repository.

### Where Rust Idiomaticity Slips (Systemic Patterns)

Despite the strong foundation, rapid AI-driven feature velocity across 180+ PRs left three recurring anti-patterns:
- **"One-file-per-crate" accretion:** Five files exceed 1,190–1,917 lines because new endpoints, subcommands, and PyO3 methods were appended to existing files rather than split along domain submodules.
- **Stringly-typed JSON assembly at HTTP and Python boundaries:** Instead of sharing typed `#[derive(Serialize, Deserialize, ToSchema)]` wire structs between `server`, `openapi`, and `client`, handlers build untyped `serde_json::Value` blobs via `json!({...})` while `openapi.rs` and `client/src/lib.rs` maintain hand-written parallel structs/parsers.
- **Swallowing or flattening errors with `.ok()` / `String`:** In UI and OIDC helpers, typed errors are prematurely collapsed into `Option` or `Result<_, String>`, losing actionable failure distinctions (most dangerously turning `503` storage errors into empty byte slices during diff rendering).

---

## 3. Concrete Examples of Low Craftsmanship & Subtle Bugs in Rust

### `RC-01` (`P1` Bug, `v0.1`): Stale `Catalog` Handle + `Cache::has_node` Write-Skipping Corrupts Recreated Repositories

- **Files:** `crates/ledge-rs-core/src/catalog.rs:183-199`, `crates/ledge-rs-core/src/repo.rs:495-516, 758-760`, `crates/ledge-rs-core/src/tree.rs:316-327`.
- **What the code does:**
  ```rust
  // catalog.rs:184
  if let Some(r) = self.cache.read().await.get(name).cloned() {
      match r.ensure_exists().await {
          Ok(()) => return Ok(r),
          ...
      }
  }
  ```
  `ensure_exists()` calls `self.protected_branches()`, which reads `_ledge/repo.json` every 10 s (`SETTINGS_TTL`), parses `RepoConfig`, **extracts only `cfg.protected_branches`**, and discards `cfg.created_ms`, `cfg.default_branch`, and `cfg.tree`.
- **Why this is a bug:** If Replica A deletes repository `"sales"` (`destroy()` deletes all `_ledge/nodes/*`) and recreates `"sales"`, Replica B's `ensure_exists()` sees the new `_ledge/repo.json`, assumes its cached `Repository` handle is still valid, retains stale `default_branch`/`created_ms` forever, **and retains its old cache namespace `ns`**. When Replica B later writes a tree containing any node hash `id` that existed in the deleted repo (such as the empty tree or a shared leaf), `Trees::write` (`tree.rs:319`) checks `if !self.cache.has_node(ns, &id)` — gets `true` — and **skips uploading `_ledge/nodes/<id>` to storage**, corrupting the recreated repository with `missing-node`.
- **Idiomatic Fix:** Compare `(cfg.created_ms, &cfg.default_branch, cfg.tree)` (or the `Version`/ETag of `_ledge/repo.json` at `open` time) inside `ensure_exists()`; return a distinct mismatch signal (or `Ok(false)`) so `Catalog::get` evicts and re-opens the repository with a fresh cache namespace.

---

### `RC-02` (`P2` Silent Corruption of UI Output, `v0.1` inside `#97`): Swallowing Storage Errors as Empty 0-Byte Files in Diffs

- **File:** `crates/ledge-rs-ui/src/pages.rs:1082-1088`.
- **What the code does:**
  ```rust
  async fn fetch(repo: &dyn Repo, reference: Option<&str>, path: &str, e: Option<&Entry>) -> Bytes {
      match (reference, e) {
          (Some(r), Some(e)) if e.size <= sql::MAX_INPUT => {
              repo.get(r, path).await.ok().flatten().unwrap_or_default()
          }
          _ => Bytes::new(),
      }
  }
  ```
- **Why this is low craftsmanship:** `.ok().flatten().unwrap_or_default()` treats `Err(Error::Storage("503 SlowDown"))` identically to an empty file (`b""`). On a transient S3/Azure error while rendering `/compare` or `/commit/{id}`, the user is shown a **false diff claiming every row/line of the file was deleted or added**, with HTTP `200 OK`!
- **Idiomatic Fix:** Return `ledge_rs_core::Result<Bytes>` from `fetch` and `render_changes`, propagating `Err` via `?` into `UiError` (`502 Bad Gateway`) so storage failures never masquerade as data diffs.

---

### `RC-03` (`P2` Performance Bug, `v0.1` inside `#97`): Full-Repository Recursive Scan & Duplicate `LIST`s on Every UI Click

- **File:** `crates/ledge-rs-ui/src/pages.rs:206-227, 556`.
- **What the code does:**
  1. `pages::tree` (`pages.rs:556`) calls `let entries = r.list(&reference, &prefix).await?;` and then loops in memory splitting on `'/'` to extract immediate subdirectories — even though `Repo::list_dir` (`crates/ledge-rs-core/src/repo/fs.rs`) already exists and skips entire subtrees in $O(\text{children} \cdot \log N)$!
  2. `Page::render` (`pages.rs:212-227`) re-opens the repository and calls `r.branches().await` and `r.tags().await` unconditionally on every page, even when `pages::repo`, `pages::compare`, and `pages::sql` already fetched `branches()` and `tags()` a few lines earlier.
- **Idiomatic Fix:** Use `r.list_dir` in `pages::tree` (and for bounded `<details>` tree navigation in `#97`), and pass pre-fetched refs into `Page::with_refs(branches, tags)`.

---

### `RC-04` (`P1` Availability / Security, `v0.1`): OIDC Unknown-`kid` Thundering-Herd Stampede

- **File:** `crates/ledge-rs-server/src/oidc.rs:185-218`.
- **What the code does:**
  ```rust
  let recently = self.keys.read().await.get(issuer)
      .and_then(|i| i.fetched)
      .is_some_and(|t| t.elapsed() < REFETCH_MIN_INTERVAL);
  if recently { return None; }
  if let Err(e) = self.refresh(issuer).await { ... }
  ```
- **Why this is low craftsmanship:** Standard check-then-act race without single-flight locking. When `REFETCH_MIN_INTERVAL` (30 s) has elapsed, 50 concurrent requests with a rotated (or attacker-forged) `kid` all see `recently == false`, drop the read lock, and fire 50 parallel discovery + 50 parallel JWKS HTTP requests to the IdP. Moreover, if `refresh()` fails transiently, `fetched` is not updated, so subsequent requests keep hammering the failing IdP on every single request.
- **Idiomatic Fix:** Maintain a per-issuer `Arc<tokio::sync::Mutex<()>>`, double-check `(kid, fetched)` after locking, and stamp `last_attempt` under the lock.

---

### `RC-05` (`P2` Async Hygiene, `v0.1` / `v0.2`): Blocking `std::fs::read_to_string` Inside Async Request Paths

- **Files:** `crates/ledge-rs-server/src/oidc.rs:138-140`, `crates/ledge-rs-client/src/lib.rs:84-88`.
- **What the code does:**
  - `Oidc::fetch` calls `std::fs::read_to_string(path)` inside an `async fn`.
  - `Credentials::header` (`client/src/lib.rs:85`) calls synchronous `std::fs::read_to_string(path)` **on every single outgoing HTTP request** when `LEDGE_TOKEN_FILE` (`Credentials::BearerFile`) is configured!
- **Why this is non-idiomatic Rust:** Synchronous filesystem syscalls on Tokio worker threads stall sibling tasks on slow/networked mounts, and re-reading + allocating the token file on every object `GET`/`PUT` is wasteful when Kubernetes projected tokens rotate at most once per hour.
- **Idiomatic Fix:** Use `tokio::fs::read_to_string` in `Oidc::fetch`, and cache `(mtime, header_value)` (or refresh at most every few seconds) in `Credentials::BearerFile`.

---

### `RC-06` (`P2` Type Safety & Duplication, `v0.2`): Untyped `json!({...})` Server Handlers vs Parallel `openapi.rs` Mirror Types

- **Files:** `crates/ledge-rs-server/src/api.rs` (`1,917` lines) and `crates/ledge-rs-server/src/openapi.rs` (`524` lines).
- **What the code does:** Virtually every handler in `api.rs` returns `ApiResult<Json<Value>>` built via `json!({"name": ..., "default_branch": ...})`, while `openapi.rs` re-declares `pub struct RepoInfo`, `pub struct BranchInfo`, `pub struct LogPage`, etc. with `#[derive(Deserialize, ToSchema)]` solely for OpenAPI generation and post-hoc test deserialization.
- **Why this is un-idiomatic Axum:** Returning `ApiResult<Json<RepoInfo>>` directly from the handler (where `RepoInfo` derives `Serialize, Deserialize, ToSchema` in a small shared `wire` / `types` module) eliminates intermediate `serde_json::Value` heap trees (`Map<String, Value>` allocations on every response), removes 400+ lines of duplicated schema definitions, and turns field typos into **compile-time errors** rather than integration-test errors.

---

### `RC-07` (`P2` Modularity, `v0.2`): Five 1,200–1,920-Line Monolith Files

- **Measured on `main` (`2436efca`):**
  1. `crates/ledge-rs-server/src/api.rs` — **1,917 lines** (auth helpers, principals, RBAC grants, repos, branches, objects, commits/merges, tags, audit, gc/fsck all in one file).
  2. `crates/ledge-rs-ui/src/pages.rs` — **1,762 lines** (layout shell, URL builders, history walk, home, overview, tree, blob, goto, raw, log, commit, compare, SQL catalog discovery, and tests).
  3. `crates/ledge-rs-core/src/repo.rs` — **1,716 lines** (`fs`, `fsck`, `gc`, `history`, `verify` were split out nicely, while staging, commit CAS rebase, 3-way merge, refs, and settings remained in `repo.rs`).
  4. `crates/ledge-rs-cli/src/main.rs` — **1,448 lines** (Clap definitions, embedded/remote dispatch, UI server, RBAC admin, audit, row-diff formatting).
  5. `crates/ledge-rs-py/src/lib.rs` — **1,349 lines** (exceptions, `Repository`, `Catalog`, `RowDiff`, `Rows`, Arrow FFI).
- **Impact:** Beyond human readability, monolithic files are the #1 driver of **multi-PR merge conflicts** in agent workflows and force `#![allow(clippy::too_many_lines)]` escapes.
- **Recommended Split (`v0.2`):**
  - `server/src/api/` -> `mod.rs` (router + authz helpers), `admin.rs` (principals, keys, access, audit), `repos.rs` (repos, settings, gc, fsck), `refs.rs` (branches, tags, history, compare), `objects.rs` (put, get, range, uploads, copy/move), ` commits.rs` (commit, merge, reset, revert).
  - `core/src/repo/` -> extract `staging.rs` and `merge.rs` alongside existing `fs.rs`, `fsck.rs`, `gc.rs`, `history.rs`, `verify.rs`.

---

### `RC-08` (`P2` Packaging Hygiene, `v0.2` `#150`): Inconsistent Cargo Features in `ledge-rs-cli`

- **File:** `crates/ledge-rs-cli/Cargo.toml:23-27`.
- **What the code does:**
  ```toml
  ledge-rs-core = { workspace = true, features = ["s3", "azure"] }
  ledge-rs-tables.workspace = true
  ledge-rs-ui.workspace = true
  object_store = { version = "0.14", features = ["aws"] }
  ```
- **Why this is sloppy:** `ledge-rs-cli` depends directly on `object_store` with `features = ["aws"]` (omitting `"azure"`), relying purely on Cargo feature unification through `ledge-rs-core` for Azure to work, and doesn't actually need a direct `object_store` dependency at all if `ledge_rs_core::ObjectStore` is re-exported (or workspace-inherited). Furthermore, `ledge-rs-ui` (pulling in all of Apache DataFusion 56 and `sqlparser`) is compiled unconditionally even when building a headless `ledge` CLI binary (`#150`).

---

### `RC-09` (`P3` Error Modeling, `v0.2`): Double Cache-Namespace Allocation & String Error Collapse

- **Files:** `crates/ledge-rs-core/src/repo.rs:384-397`, `crates/ledge-rs-core/src/tree.rs:247`, `crates/ledge-rs-ui/src/sql.rs:82`.
- **Details:**
  1. `Repository::from_parts` calls `Trees::with_cache(...)` (which calls `Cache::namespace()`, consuming ID `2k+1`) and then allocates a *second* `ns: crate::Cache::namespace()` on `Inner` (consuming ID `2k+2`), even though `cache::Key::Node(ns, TreeId)` and `cache::Key::Commit(ns, CommitId)` are already distinct enum variants. Sharing one `ns` per `Repository` instance is cleaner and halves namespace churn.
  2. `crates/ledge-rs-ui/src/sql.rs` uses `type Res<T> = Result<T, String>`, discarding structured parse vs memory-limit vs execution errors.

---

### Note on Craftsmanship Gaps Already Caught & Fixed in `#182`

During implementation of `#153` (`#182`), three craftsmanship bugs from `#177` were found and remediated on `main`:
1. **Process-global `OnceLock<Settings>`** in `server/src/audit.rs` prevented testing multiple audit configurations in one test binary; replaced by an injectable `Arc<Audit>` layer.
2. **Nested Axum router URI stripping:** `audit::requests` used `req.uri().path()` instead of `OriginalUri`, logging `/ui/r/sales` as `/r/sales` and `/ui` as `/`.
3. **Missing `Principal` on `/ui` (`AuthMode::None` and `/ui/login`) and missing `subject`/`details` on `POST` admin events** (`POST /principals`, `POST /access`, `POST /repos`).

---

## 4. Is the Python Part (`crates/ledge-rs-py` & `python/ledgers/`) Pythonic?

### Verdict: **Strong Systems Foundation, Incomplete Python Idioms (`B`)**

Whoever designed the PyO3/Arrow boundary made two **genuinely elite** choices that most Python bindings get wrong:
1. **Zero-copy Arrow `PyCapsule` Interface (`__arrow_c_stream__` at `lib.rs:1289-1305`):** Exporting `RowDiff.added` and `RowDiff.removed` via the Arrow C Stream PyCapsule protocol allows `polars.DataFrame(diff.added)`, `pyarrow.table(diff.added)`, and DuckDB to consume row diffs directly in C/Rust memory without linking against `pyarrow` at compile time or converting through Python objects.
2. **Systematic GIL Release & Commit-Pinned Ranged `fsspec` Reads:** Every Tokio operation runs inside `py.detach(|| runtime().block_on(...))` (`lib.rs:128`), so multi-threaded Python pipelines scale across cores. And `LedgeFile._pin` (`fs.py:331-352`) pins ranged Parquet reads to the exact commit SHA resolved at `open()` time so concurrent branch advances never tear a multi-range read.

**However**, outside those two highlights, a seasoned Python data engineer inspecting `ledgers` will immediately spot **seven un-Pythonic or low-craftsmanship patterns**:

---

### `PY-01` (`P1` Low Craftsmanship, Fix in `v0.1`): `Rows.to_pylist()` Serializes Arrow to a JSON String and Calls Python's `json.loads()`

- **File:** `crates/ledge-rs-py/src/lib.rs:1281-1285`.
- **Actual code on `main`:**
  ```rust
  fn to_pylist<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
      let rows = ledge_rs_tables::json_rows(&self.batch).map_err(tables_to_py)?;
      let text = serde_json::to_string(&rows).map_err(|e| LedgeError::new_err(e.to_string()))?;
      py.import("json")?.call_method1("loads", (text,))
  }
  ```
- **Why this is low craftsmanship:**
  1. Converts an in-memory typed Arrow `RecordBatch` -> `Vec<BTreeMap<String, serde_json::Value>>` -> one huge UTF-8 JSON `String` -> acquires the GIL -> imports Python's `json` module -> re-parses the entire JSON string back into Python `list[dict]`!
  2. **Destroys Python data types:** Arrow `Date32`/`Date64` and `Timestamp` columns come back as raw ISO strings instead of `datetime.date` / `datetime.datetime`; `Binary` columns fail or stringify instead of returning Python `bytes`; and `NaN`/`Infinity` floats fail `serde_json` serialization (`null` degradation).
- **Pythonic Fix:** Walk the Arrow `RecordBatch` columns directly in PyO3 (`BooleanArray` -> `PyBool`, `Int*Array` -> `PyInt`, `Float*Array` -> `PyFloat`, `StringArray`/`StringViewArray` -> `PyString`, `BinaryArray` -> `PyBytes`, `Date32Array` -> `PyDate`, `Timestamp*Array` -> `PyDateTime` with UTC `tzinfo`, `Decimal128Array` -> `decimal.Decimal`) building `PyList` of `PyDict` directly in one pass.

---

### `PY-02` (`P1` Un-Pythonic API Contract, Fix in `v0.1`): Custom Exceptions Do Not Subclass Standard Python Builtin Exceptions

- **Files:** `crates/ledge-rs-py/src/lib.rs:28-92`, `crates/ledge-rs-py/python/ledgers/_ledgers.pyi:6-18`, `crates/ledge-rs-py/python/ledgers/fs.py:114-116, 138-140, 166-168, 195-196`.
- **Problem:** Every exception inherits *only* from `LedgeError(Exception)`:
  - Calling `repo.create_branch("bad/name")` raises `InvalidArgumentError`, which is **not** a `ValueError`.
  - Calling `repo.resolve("nonexistent")` raises `NotFoundError`, which is **not** a `FileNotFoundError` or `LookupError`.
  - Calling an admin method without privileges raises `PermissionDeniedError`, which is **not** a `PermissionError`.
  - You can see the pain inside `ledge-rs`'s *own* `fs.py`, which has to wrap call after call in `try: ... except ledgers.NotFoundError as e: raise FileNotFoundError(path) from e`!
- **Pythonic Fix (Before `v0.1.0` Freezes the API):**
  PyO3's `create_exception!` accepts a tuple of base classes (multiple inheritance is idiomatic in Python specifically for library + stdlib exception compatibility, e.g. `requests` and `botocore` / `fsspec`):
  - `NotFoundError(LedgeError, FileNotFoundError)`
  - `AlreadyExistsError(LedgeError, FileExistsError)`
  - `InvalidArgumentError(LedgeError, ValueError)`
  - `PermissionDeniedError(LedgeError, PermissionError)`
  Existing `except ledgers.LedgeError:` and `except ledgers.NotFoundError:` callers continue working unchanged, while idiomatic Python `except FileNotFoundError:` and `except ValueError:` work natively.

---

### `PY-03` (`P1` Performance Footgun, Fix in `v0.1`): Serial Upload Loop in `Repository.commit_files`

- **File:** `crates/ledge-rs-py/src/lib.rs:777-792`.
- **Actual code on `main`:**
  ```rust
  for (path, data) in files {
      let entry = match data {
          Some(d) => Some(repo.upload(Bytes::from(d), &core::ObjectOptions::default()).await?),
          None => None,
      };
      changes.insert(path, entry);
  }
  ```
- **Why this hurts Python users:** `commit_files` is advertised as the fast batch-commit API for Python pipelines. Uploading `N` files sequentially means 200 small partition files over a 25 ms S3 RTT take **5 full seconds** instead of ~300 ms!
- **Fix:** Use `futures::stream::iter(files).map(...).buffer_unordered(16).try_collect().await?` while the GIL is detached.

---

### `PY-04` (`P2` Memory Footgun, `v0.2`): Double-Copying Bytes & Whole-File Buffering on `fsspec` Writes

- **Files:** `crates/ledge-rs-py/src/lib.rs:580-600, 767-775`, `crates/ledge-rs-py/python/ledgers/fs.py:359-363`.
- **Problems:**
  1. `Repository.put(..., data: &[u8])` and `commit_files(..., files: BTreeMap<String, Option<Vec<u8>>>)` force the entire object into Python memory and copy it again into Rust (`Bytes::copy_from_slice` / `Vec<u8>`), with no support for file paths (`PathLike`) or readable binary file-like streams (`io.BufferedReader`), even though `#167` added constant-memory `Repo::put_stream` and `Repo::upload_stream`!
  2. In `fs.py:359-363`:
     ```python
     def _upload_chunk(self, final: bool = False) -> bool:
         if not final:
             return False  # keep buffering: ledge stores each object in one write
         self.fs.pipe_file(self.path, self.buffer.getvalue())
         return True
     ```
     Writing a 4 GB Parquet dataset via `df.write_parquet("ledge://silver/run-1/events.parquet")` buffers all 4 GB inside `io.BytesIO` in Python RAM before uploading a single byte!
- **Pythonic Fix (`v0.2`):** Add `Repository.put_file(branch, path, local_path_or_fileobj)` / chunked writer backed by an async channel feeding `Repo::put_stream`, and wire `LedgeFile._initiate_upload` / `_upload_chunk` to push 8 MiB chunks straight into that stream in constant memory.

---

### `PY-05` (`P2` Ergonomics, `v0.2`): Information-Destroying Tuples in `diff()` / `uncommitted()` and Raw `time_ms` Dicts

- **File:** `crates/ledge-rs-py/src/lib.rs:815-885`.
- **Problems:**
  1. `repo.diff(left, right)` and `repo.uncommitted(branch)` call `self.inner.diff(...)`, which returns full `Change { path, left: Option<Entry>, right: Option<Entry> }` (including before/after byte sizes, BLAKE3 checksums, `mtime_ms`, and user metadata) — and **throws both `Entry` structs away**, returning `list[tuple[str, str]]` (`[("orders.parquet", "changed")]`)! A Python user who wants sizes or checksums of changed files has to make $2N$ extra `repo.stat()` calls! Keep `detail: bool = False` (matching `repo.list(..., detail=True)`!) so `repo.diff(a, b, detail=True)` returns full before/after stats without breaking existing 2-tuple callers.
  2. Every metadata return (`stat`, `log`, `gc`, `fsck`, `verify_signatures`) is an untyped plain `dict` with raw integer `time_ms` / `mtime_ms` instead of `datetime.datetime` (UTC) or lightweight frozen `@pyclass` / `NamedTuple`-like records supporting attribute access (`commit.id`, `commit.committed_at`).

---

### `PY-06` & `PY-07` (`P2` Pythonic Polish, `v0.1` / `v0.2`): Incomplete Container Protocols (`__len__`, `__iter__`, `__getitem__`) and Missing Branch Context Manager

- **Incomplete Container & Sequence Protocols (`v0.1`, trivial 25-line addition in `PY-06`):**
  - `Catalog` (`crates/ledge-rs-py/src/lib.rs:1182`) implements `__contains__` (`"sales" in catalog`), which in idiomatic Python (`collections.abc.Collection` / `Mapping`) makes omitting `__len__` (`len(catalog)`), `__iter__` (`for name in catalog:`), and `__getitem__` (`catalog["sales"]` as shorthand for `catalog.repo("sales")`) jarring.
  - `Rows` (`crates/ledge-rs-py/src/lib.rs:1272`) implements `__len__`, `__repr__`, and `__arrow_c_stream__`, but neither `__bool__` nor `__iter__` (`for row in diff.added:`).
- **Missing Context Manager (`v0.2`, `PY-07`):**
  - `ledge`'s core Python workflow is *"create ephemeral run branch -> write outputs -> commit -> merge (or cleanup on exception)"*. Providing a context manager in `python/ledgers/__init__.py` (e.g. `with repo.run_branch("run-42", merge_into="main") as branch:`) turns 15 lines of boilerplate into 3 lines of idiomatic Python.

---

## 5. Instructions for the Planning & Implementation Agent

Use this table to file/update GitHub Issues and group fixes without cross-PR conflicts:

| Finding IDs | Target Milestone | Priority & Size | Action for Planning Agent |
| --- | --- | --- | --- |
| `RC-01` (`AR-11`) | **`v0.1 public`** | `P1`, `size: S`, `bug`, `area: core` | File dedicated `v0.1` bug issue; fix `Repository::ensure_exists` / `Catalog::get` to check `RepoConfig` identity (`created_ms`, `default_branch`, `tree`) and evict/reopen stale handles; cross-comment `#37` about `Cache::has_node` + future node GC. |
| `RC-04` + `RC-05` (server half, `AR-12`) | **`v0.1 public`** | `P1`, `size: S`, `area: server`, `area: security` | File dedicated `v0.1` issue; add per-issuer single-flight `tokio::sync::Mutex` around `Oidc::refresh` and switch `Oidc::fetch` to `tokio::fs::read_to_string`; add concurrent unknown-`kid` stampede test in `crates/ledge-rs-server/tests/auth.rs` asserting `jwks_hits == 1`. |
| `PY-01`, `PY-02`, `PY-03`, `PY-06` (`AR-13`) | **`v0.1 public`** | `P1`, `size: S`, `area: python` | File dedicated `v0.1` issue (must land before `v0.1.0` PyPI API freeze!): (1) native Arrow-to-Python `Rows.to_pylist()`, (2) dual-inherit stdlib exceptions (`FileNotFoundError`, `FileExistsError`, `ValueError`, `PermissionError`) + clean up `fs.py` wrappers, (3) `buffer_unordered(16)` in `commit_files`, (4) add `__len__`, `__iter__`, and `__getitem__` on `Catalog` (plus `__iter__` on `Rows`) and update `_ledgers.pyi`. |
| `RC-02`, `RC-03` (`AR-14`) | **`v0.1 public`** | `P2` (fold into `#97`) | Append acceptance bullets to `#97`: propagate storage errors in `fetch()` instead of `.ok().flatten().unwrap_or_default()`, replace `r.list` with `r.list_dir` in `pages::tree`, and reuse preloaded refs via `Page::with_refs`. |
| `RC-06`, `RC-07`, `RC-09` | **`v0.2 real-world data`** | `P2`, `size: M`, `area: server`, `area: core` | File `v0.2` modularity & typed-handler issue: split `api.rs`, `repo.rs`, `cli/src/main.rs`, and `py/src/lib.rs` into focused submodules, and return typed `Json<T>` (`Serialize + ToSchema`) directly from server handlers. |
| `RC-05` (client) + `RC-08` | **`v0.2 real-world data`** | `P2`, `size: S`, `area: cli`, `area: client` | Append to `#150` (lean CLI Cargo features): fix direct `object_store` feature mismatch in `crates/ledge-rs-cli/Cargo.toml` and cache `Credentials::BearerFile` token reads by `mtime`/TTL. |
| `PY-04`, `PY-05`, `PY-07` | **`v0.2 real-world data`** | `P2`, `size: M`, `area: python` | File `v0.2` Python streaming & ergonomics issue: streaming `put_file` + chunked `LedgeFile._upload_chunk` over `Repo::put_stream`, `detail: bool = False` `@overload` on `diff()`/`uncommitted()`, and `with repo.run_branch(...)` context manager. |
| `RC-10`, `RC-11` (2026-12-22 amendment) | **`v0.2 real-world data`** | `P3`, `size: S`, `area: server`, `area: client` | Fold into `#192` (server & client cleanup): guard `ledge_auth_verifications_waiting` with an RAII `Drop` guard across `ARGON2_SLOTS.acquire().await`, and `drop(resp)` before `tokio::time::sleep` in `Client::execute`. |

---

## 6. Amendment (2026-12-22 — Request-Limits Wave `#45` Review Notes)

- **Baseline:** `main` at `6070e2fc` after merging `#222` (`ledge-rs-server`), `#223` (`ledge-rs-client`), and `#224` (Helm chart).
- **Context:** All `v0.1` blockers from Sections 3–5 (`RC-01` in `#196`, `RC-02`/`RC-03` in `#199`/`#205`/`#212`, `RC-04`/`RC-05` server half in `#197`, `RC-08` in `#218`, and `PY-01`–`PY-03`/`PY-06` in `#198`) have landed on `main`. Architectural review of the `#45` request-limits wave (`#222`–`#224`) approved all three PRs and recorded two non-blocking Rust async-hygiene notes for `v0.2` (`#192`):

### `RC-10` (`P3` Async Cancellation Hygiene, `v0.2` `#192`): Cancel-Unsafe Gauge Increment Across `ARGON2_SLOTS.acquire().await`

- **File:** `crates/ledge-rs-server/src/principals.rs:112-121` (introduced in `#222`).
- **What the code does:**
  ```rust
  async fn argon2<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Error> {
      let waiting = metrics::gauge!("ledge_auth_verifications_waiting");
      waiting.increment(1.0);
      let permit = ARGON2_SLOTS.acquire().await;
      waiting.decrement(1.0);
      let _permit = permit.map_err(|e| corrupt("argon2", e))?;
      tokio::task::spawn_blocking(f)
          .await
          .map_err(|e| corrupt("argon2", e))
  }
  ```
- **Why this is non-idiomatic async Rust:** `tokio::sync::Semaphore::acquire` is cancel-safe for semaphore permits, **but** manual increment/decrement pairs spanning an `.await` point are not: if Hyper cancels the HTTP request future while queued on `ARGON2_SLOTS.acquire().await` (client disconnect or timeout), `waiting.decrement(1.0)` never executes and `ledge_auth_verifications_waiting` permanently drifts upward by `+1.0`.
- **Idiomatic Fix:** Decrement in `Drop` on a stack guard dropped immediately after `acquire().await` resolves:
  ```rust
  struct WaitingGuard;
  impl Drop for WaitingGuard {
      fn drop(&mut self) {
          metrics::gauge!("ledge_auth_verifications_waiting").decrement(1.0);
      }
  }
  metrics::gauge!("ledge_auth_verifications_waiting").increment(1.0);
  let waiting = WaitingGuard;
  let permit = ARGON2_SLOTS.acquire().await;
  drop(waiting);
  ```

---

### `RC-11` (`P3` Connection-Pool Hygiene, `v0.2` `#192`): Holding Unread `429` `Response` Across `Retry-After` Sleep

- **File:** `crates/ledge-rs-client/src/lib.rs:361-366` (introduced in `#223`).
- **What the code does:**
  ```rust
  match again {
      Some(next) if resp.status() == StatusCode::TOO_MANY_REQUESTS => {
          tokio::time::sleep(retry_after(&resp, attempt)).await;
          req = next;
          attempt += 1;
      }
      _ => return Ok(resp),
  }
  ```
- **Why this is suboptimal:** `resp` remains live in the `match` arm's stack frame across `tokio::time::sleep(...).await` (up to `MAX_RETRY_WAIT = 30 s`), keeping the unread `reqwest::Response` body handle and underlying connection slot alive throughout the backoff window instead of releasing it before sleeping.
- **Idiomatic Fix:** Extract the wait duration and `drop(resp)` before awaiting the timer:
  ```rust
  Some(next) if resp.status() == StatusCode::TOO_MANY_REQUESTS => {
      let wait = retry_after(&resp, attempt);
      drop(resp);
      tokio::time::sleep(wait).await;
      req = next;
      attempt += 1;
  }
  ```

---

## Attestation

- [x] I have not read lakeFS source code (any version) while working on this audit, and no lakeFS source was given to any AI tool used for it.
