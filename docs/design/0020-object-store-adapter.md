# `object_store` adapter: exposing a ref or branch as an `ObjectStore`

- **Status:** Implemented (#55)
- **Date:** 2026-12-24
- **Crates:** `ledge-rs-core` (new module, zero new dependencies)
- **Issues:** #55 (unblocks #51 DataFusion ranged Parquet reads and #271 `deltalake-ledge`)

## Problem

Data tools in the Rust ecosystem — Apache DataFusion (#51), Parquet readers, and `delta-rs` (#271) — read and write storage through `object_store::ObjectStore`. Today `ledge-rs` exposes versioned data only through `ledge_rs_core::Repo`. Consumers that want DataFusion or `delta-rs` over a `ledge-rs` ref must either buffer entire files into memory (as `/ui` SQL currently does) or build their own bridge.

We need an `object_store::ObjectStore` implementation (targeting `object_store = "0.14"`, already a direct dependency of `ledge-rs-core`) that exposes a single repository ref or branch through `Arc<dyn Repo>`. Because it talks only to `Repo`, the same adapter works identically against:

- an embedded `ledge_rs_core::Repository` (local, S3, or Azure bucket), and
- a remote `ledge_rs_client::RemoteRepository` (HTTP to `ledge-server`).

## Design

### Placement and constructors

Implemented as the `ref_store` module in `ledge-rs-core` (`crates/ledge-rs-core/src/ref_store/{mod,convert,read,list,write,multipart}.rs`, mirroring `audit/` and `tree/`), re-exported from `lib.rs` as `RefStore`. It holds:

- `repo: Arc<dyn Repo>`
- `reference: String` (resolved commit ID, ref expression, or branch name)
- `mode: Mode` (`Pinned`, `Following`, or `Writable`)

Constructors:

- `RefStore::read_only(repo: Arc<dyn Repo>, reference: &str) -> Result<Self>` *(async)* — resolves `reference` once via `repo.resolve` and returns a read-only view pinned to that `CommitId`, matching `read_table` and the `ledge://` `fsspec` filesystem so multi-request reads (e.g. Parquet footer then column chunks) never mix bytes from different commits. Every mutating method returns `Error::NotSupported`.
- `RefStore::at_commit(repo: Arc<dyn Repo>, commit: CommitId) -> Self` — synchronous pinned read-only view when the caller already has a `CommitId`.
- `RefStore::following(repo: Arc<dyn Repo>, reference: impl Into<String>) -> Self` — explicit live-following read-only view that resolves `reference` on every request (sees new commits and uncommitted changes on a branch; multi-request reads are not snapshot-isolated).
- `RefStore::writable(repo: Arc<dyn Repo>, branch: impl Into<String>) -> Self` — reads include uncommitted changes on `branch`; writes stage uncommitted changes on `branch`. The caller commits explicitly via `Repo::commit` (or manages branch lifecycle separately).
- `reference(&self) -> &str` and `is_writable(&self) -> bool` accessors.

`Display` formats as `RefStore(<commit>)` when pinned, `RefStore(<reference>, following)` when live-following, or `RefStore(<branch>, rw)` when writable. It implements `Debug`, `Send`, and `Sync` automatically since `Repo: Send + Sync + Debug`.

### Path normalization

`object_store::path::Path` stores normalized, slash-separated segments with no leading or trailing slash. `ledge-rs-core` uses the same convention for object paths, except that:

- an empty `Path` maps to `""` for listing prefixes (`list`, `list_with_delimiter`) and is rejected with `Error::Invalid` / `object_store::Error::Generic` for single-object reads or writes;
- `Path::parse(&key)` converts repository keys back into `object_store::path::Path` on listing results (falling back to an error if a stored key is invalid).

### Metadata mapping (`Entry` → `ObjectMeta` & `Attributes`)

| `ledge_rs_core::Entry` | `object_store::ObjectMeta` / `Attributes` | Notes |
| --- | --- | --- |
| path string | `location: Path` | parsed from the listed/requested key |
| `mtime_ms` | `last_modified: DateTime<Utc>` | `std::time::SystemTime` from `UNIX_EPOCH ± Duration::from_millis(mtime_ms)` converted via `From<SystemTime>` (falling back to `UNIX_EPOCH` if out of range), avoiding a direct `chrono` dependency |
| `size` | `size: u64` | exact byte count |
| `checksum` | `e_tag: Option<String>` | `Some(entry.checksum.clone())` if non-empty |
| — | `version: None` | commit pinning handles immutability |
| `content_type` | `Attribute::ContentType` | included when `Some` |
| `metadata` | `Attribute::Metadata(k.into(), v.into())` | user metadata entries |

### Method-by-method mapping onto `Repo`

`object_store = "0.14"` requires the following `ObjectStore` methods (matching `crates/ledge-rs-core/src/local.rs`):

| `ObjectStore` method | Behavior on `RefStore` |
| --- | --- |
| `get_opts(location, options)` | Reject `options.version`. If `options.head` is true, call `repo.stat(ref, path)`, validate preconditions via `GetOptions::check_preconditions`, resolve `options.range` if present, and return `GetResultPayload::Stream(empty)` with `meta` and `attributes`. Otherwise translate `GetRange::{Bounded, Offset, Suffix}` to `ByteRange::{Bounded, From, Suffix}` and call `repo.read_stream` / `repo.read_range` (handling `Suffix(0)` and `Suffix(n)` on 0-byte objects as empty ranges `len..len` to match `object_store` semantics), then call `options.check_preconditions(&meta)`. `read_stream` / `read_range` return `BoxStream` directly, so large files never buffer in RAM. |
| `get_ranges(location, ranges)` | Fetch each range with `repo.get_range(ref, path, ByteRange::Bounded { start, end })` via `stream::iter(...).buffered(8)` so order is preserved and at most 8 range requests are in flight at once. |
| `list(prefix)` | Currently calls `repo.list(ref, prefix_str)` and yields `ObjectMeta` items as a stream. Note: `Repo::list` is non-paginated today; once #149 adds paginated `Repo::list`, this adapter switches to streaming pages without changing its public API. |
| `list_with_offset(prefix, offset)` | Calls `list(prefix)` and filters to `meta.location > offset`. |
| `list_with_delimiter(prefix)` | Calls `repo.list_dir(ref, dir_prefix, after, PAGE_SIZE)` in a loop (normalizing `dir_prefix` to end with `/` when non-empty), collecting `objects` and `common_prefixes`. Uses `list_dir` directly so large directories do not need a full leaf scan in `list`. |
| `put_opts(location, payload, opts)` | If `!writable`, return `NotSupported`. Convert `opts.mode`: `PutMode::Overwrite` calls `repo.put` for single-chunk payloads or `repo.put_stream` for multi-chunk `PutPayload`. For `PutMode::Create` and `PutMode::Update(_)`, return `NotSupported` — see **Conditional writes** below. `ObjectOptions` carries `content_type` and `metadata` from `opts.attributes`; any other `Attribute` variant returns `NotSupported`. |
| `put_multipart_opts(location, opts)` | If `!writable`, return `NotSupported`. Enqueue each `put_part` call synchronously into an ordered `tokio::sync::mpsc::unbounded_channel` feeding a `try_unfold` `UploadStream` into a spawned `repo.put_stream(branch, path, stream, &object_opts)`. Separate `oneshot` channels handle completion (`finish_tx`, sent only by `complete()`), immediate cancellation (`abort_tx`, sent by `abort()` and `Drop` and selected with `biased;` so unpolled `UploadPart` futures cannot deadlock `abort()`), and per-part acknowledgement (`ack_tx`, sent after the part's chunks are yielded). |
| `delete_stream(locations)` | If `!writable`, yield `NotSupported` for each path. Otherwise delete each location via `repo.delete(branch, path)`. |
| `copy_opts(from, to, options)` | If `!writable`, return `NotSupported`. `CopyOptions` has `{ source_ref: None, recursive: false }` (always overwrites, no `Create` mode), so `CopyMode::Create` returns `NotSupported` for the same atomicity reason as `PutMode::Create`; `CopyMode::Overwrite` checks `stat` for `src == dst` self-copy, otherwise calls `repo.copy(branch, from, to, &CopyOptions { source_ref: None, recursive: false })`. Zero-copy metadata operation. |
| `rename_opts(from, to, options)` | If `!writable`, return `NotSupported`. `RenameTargetMode::Create` returns `NotSupported` for the same atomicity reason as `PutMode::Create`; `RenameTargetMode::Overwrite` calls `repo.rename(branch, from, to, false)` (or `stat` for self-rename). |

### Conditional writes (`PutMode::Create` / `PutMode::Update`)

`ledge-rs` staging is branch-scoped and validated at `commit` time, not per-key CAS at `put` time. In particular:

- A `stat` followed by `put` is **not** atomic against concurrent writers on the same branch.
- `delta-rs` (#271) relies on atomic `PutMode::Create` (put-if-absent) when writing `_delta_log/*.json`.

Therefore, this adapter should **not** silently fake `PutMode::Create` or `PutMode::Update` with a racy `stat`+`put`. In v1 of the adapter:

- `PutMode::Overwrite` stages the object on `branch`.
- `PutMode::Create` and `PutMode::Update` return `object_store::Error::NotSupported`.
- Atomic log commits for `delta-rs` belong in `deltalake-ledge` (#271), which implements Delta's `LogStore` directly over `Repo::commit_changes` (or `commit_changes` with expected head, #266).

### Error mapping

| `ledge_rs_core::Error` | `object_store::Error` |
| --- | --- |
| `Error::NotFound(p)` / `Error::CommitCollected(_)` | `Error::NotFound { path, source }` |
| `Error::AlreadyExists(p)` | `Error::AlreadyExists { path, source }` |
| `Error::Unauthenticated(_)` | `Error::Unauthenticated { path, source }` |
| `Error::Forbidden(_)` | `Error::PermissionDenied { path, source }` |
| `Error::RangeNotSatisfiable { .. }` | `Error::Generic { store, source }` (or `Invalid` range error) |
| `Error::Store(e)` | pass through `e` directly |
| all other variants (`Invalid`, `ConcurrentUpdate`, `BranchProtected`, `Remote`, `Io`, `Corrupt`, …) | `Error::Generic { store: "RefStore", source: Box::new(err) }` |

### Range translation

`object_store::GetRange` maps cleanly onto `crate::ByteRange`:

- `GetRange::Bounded(r)` → `ByteRange::Bounded { start: r.start, end: r.end }` (if `r.start >= r.end`, return an invalid-range error).
- `GetRange::Offset(n)` → `ByteRange::From(n)`.
- `GetRange::Suffix(n)` → `ByteRange::Suffix(n)`.

Note: `object_store::GetResult` requires `range: Range<u64>`, which `repo.read_range` already returns resolved and clamped to the object size.

### Failure modes and resource bounds

- **Memory:** `get_opts` uses `repo.read_stream` / `repo.read_range` (constant memory for any file size). `put_multipart_opts` streams parts in call order via `mpsc::unbounded_channel` + `oneshot` handoffs into `repo.put_stream` (note: an eagerly polled `put_part` may hold its payload until preceding parts drain).
- **Concurrency:** `RefStore` holds no internal mutable state or locks. Concurrent `get_ranges` calls cap in-flight requests at 8 so a wide Parquet projection does not overwhelm the remote server's rate limit (design 0014: 200 rps / burst 1,000 per principal).
- **GC race on long-lived readers:** If `reference` is a commit ID or deleted branch whose data GC later deletes, `read_stream` / `read_range` return `Error::CommitCollected`, which surfaces as `object_store::Error::NotFound`.
- **Uncommitted visibility:** `RefStore::read_only` pins to the resolved commit at open and never sees later commits or uncommitted writes. Only `RefStore::following` and `RefStore::writable` resolve a branch on each request and see uncommitted writes (matching `Repo::stat` / `Repo::list` / `Repo::read_stream`).

### Testing

- Covered against **both**:
  - embedded `Repository` (over `InMemory`) in `crates/ledge-rs-core/tests/ref_store.rs`, and
  - `RemoteRepository` (HTTP, with and without auth) in `crates/ledge-rs-client/tests/conformance.rs`.
- Cases verified:
  1. `read_only` (async, pinned to commit), `read_only` on a missing ref (`NotFound`), and `following` (live) all reject writes (`put`, `put_multipart`, `delete`, `delete_stream`, `copy`, `rename`) with `NotSupported`.
  2. `read_only` vs `at_commit` vs `following` snapshot isolation (new commits and uncommitted writes).
  3. `get`, `head`, `get_opts` with `Bounded` / `Offset` / `Suffix` / `Suffix(0)` / empty-object `Suffix(n)`, `if_match` / `if_none_match` / `if_modified_since` / `if_unmodified_since`, `version` rejection, and `get_ranges` (>8 ranges in exact order, empty slice on existing/missing path).
  4. `collected_commit_surfaces_as_not_found`: a retired/GC'd commit surfaces as `object_store::Error::NotFound`.
  5. `list`, `list_with_offset`, `list_with_delimiter` (directory boundaries, nested prefixes, sorted `common_prefixes`, and >1,000-entry `list_dir` pagination).
  6. `writable`: `put_opts(Overwrite)` (single and multi-chunk), `put_multipart_opts` (parallel order, abort, abort with unpolled `UploadPart` alive, dropped part, dropped upload, 0-part complete, post-complete error), `delete`, `copy_opts`, `rename_opts`, verifying changes stay **uncommitted** until `Repo::commit`.
  7. `PutMode::Create`, `PutMode::Update`, `CopyMode::Create`, `RenameTargetMode::Create`, and unsupported `Attribute` variants return `NotSupported`.
- Follow-up (#51): DataFusion ranged Parquet read smoke test in `ledge-rs-ui`.

## Alternatives considered

1. **A separate crate (`ledge-rs-object-store`).** Rejected: `object_store = "0.14"` is already a direct dependency of `ledge-rs-core`, so a separate crate adds workspace/release overhead with no dependency savings.
2. **Wrapping `Repository` instead of `Arc<dyn Repo>`.** Rejected: `ledge-rs-ui`, CLI, and remote clients use `Arc<dyn Repo>`. Writing against `Repo` covers both embedded and HTTP backends with one implementation.
3. **Auto-committing every `put` / `delete`.** Rejected: creates one commit per file (catastrophic for multi-file writes and Parquet partitions) and breaks atomic commits. Staging on a branch keeps `put` cheap and leaves commit boundaries to the caller.
4. **Emulating `PutMode::Create` with `stat` + `put`.** Rejected: non-atomic under concurrency, which would silently corrupt tables for callers like `delta-rs` that depend on conditional puts for correctness.

## Decisions (2026-12-24 – 2026-12-25)

1. **Type name (updated per PR #331 review):** `RefStore` (`crates/ledge-rs-core/src/ref_store/`, re-exported from `lib.rs`), because read-only stores can target any ref (branch, tag, or commit ID).
2. **`writable` scope:** Ship read-only (`read_only`, `at_commit`, `following`) and `writable` (uncommitted staging on a branch; `PutMode::Create`/`Update`, `CopyMode::Create`, and `RenameTargetMode::Create` return `NotSupported`).
3. **`get_ranges` concurrency cap:** Bounded concurrency of **8** in-flight range requests per call.
4. **Snapshot pinning (updated per PR #331 review):** `RefStore::read_only(repo, reference)` is async and resolves `reference` once to pin an immutable commit by default (matching `read_table` and `ledge://` `fsspec`). `RefStore::at_commit(repo, commit_id)` provides the synchronous constructor when the caller already has a `CommitId`, and `RefStore::following(repo, reference)` opts into live resolution on every request.
5. **Module layout (PR #331 review):** Split into `ref_store/{mod,convert,read,list,write,multipart}.rs` to keep each file small and cohesive (mirroring `audit/` and `tree/`).

## Sources

No lakeFS material is involved.

| Source | Accessed | What it informed |
| --- | --- | --- |
| `object_store` crate v0.14 trait surface (in-tree usage in `crates/ledge-rs-core/src/local.rs`) | 2026-12-24 | Required `ObjectStore` methods, `PutMode`, `GetOptions`, `ListResult` |
| `crates/ledge-rs-core/src/api.rs`, `entry.rs`, `error.rs`, `range.rs` | 2026-12-24 | `Repo` trait methods, `Entry` fields, `Error` variants, `ByteRange` resolution |
| `docs/design/0014-request-limits.md`, `0016-collected-commits.md` | 2026-12-24 | Server rate limits (200 rps / burst 1,000), `Error::CommitCollected` |
| `docs/architecture-review-2026-12.md` (`AR-08`) | 2026-12-24 | Pulling #55 and #51 into `v0.2` after streaming `Repo` (#146) |

- [x] I did not consult lakeFS source code (any version) for this design.
