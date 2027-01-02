import os
from collections.abc import Iterable, Iterator, Mapping
from typing import Any, BinaryIO, Literal, Protocol, overload

from ledgers._records import (
    Change,
    CommitInfo,
    FsckReport,
    GcReport,
    ListEntry,
    Locations,
    ObjectStat,
    SignatureReport,
)

__version__: str

class LedgeError(Exception):
    """Base class for ledge errors."""
class NotFoundError(LedgeError, FileNotFoundError):
    """Repository, branch, ref or path not found. Also a FileNotFoundError."""
class AlreadyExistsError(LedgeError, FileExistsError):
    """Repository, branch or tag already exists. Also a FileExistsError."""
class InvalidArgumentError(LedgeError, ValueError):
    """Malformed name, path or ref. Also a ValueError."""
class ConflictError(LedgeError):
    """Merge conflict; `args[1]` lists the paths."""
class ConcurrentUpdateError(LedgeError):
    """The branch moved concurrently; retry."""
class NoChangesError(LedgeError):
    """Nothing to commit."""
class NothingToMergeError(LedgeError):
    """The destination already contains the source."""
class DirtyBranchError(LedgeError):
    """Destination branch has uncommitted changes."""
class BranchProtectedError(LedgeError):
    """The branch is protected: it accepts only merges."""
class AuthenticationError(LedgeError):
    """The service rejected the credentials."""
class PermissionDeniedError(LedgeError, PermissionError):
    """The caller may not do this (admin only). Also a PermissionError."""
class CommitCollectedError(NotFoundError):
    """The commit was garbage-collected: some of its data was deleted, so it can't be read in full or used for a branch, tag, reset or merge. A NotFoundError."""

class TypeCoercionWarning(UserWarning):
    """A table's column was cast because the file format can't store its type (for example a list column written to CSV becomes JSON text). Silence it, or turn it into an error, with `warnings` filters; `write_table(..., strict=True)` refuses the cast instead."""

class ArrowStreamExportable(Protocol):
    """A table that exports the Arrow `PyCapsule` interface: a Polars, pandas
    (2.2+), PyArrow or DuckDB table, a `TableReader`, and many others."""

    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...

ChangeKind = Literal["added", "removed", "changed"]
Compression = Literal["none", "snappy", "gzip", "lz4", "zstd", "brotli"]
Strategy = Literal["fail", "source-wins", "dest-wins"]

class ObjectWriter:
    """A chunked streaming writer for one object on a branch (`Repository.open_write`).

    Chunks written via `write()` stream straight to storage through a bounded
    queue (`Repo::put_stream`), keeping memory constant regardless of object
    size. Call `finish()` (or use as a context manager) to stage the object;
    `abort()` or exiting with an exception discards the upload without staging
    a partial file."""

    @property
    def closed(self) -> bool:
        """`True` after `finish()`, `abort()` or `close()`."""
    def write(self, data: bytes | bytearray | memoryview) -> int:
        """Stream one chunk of bytes into the upload. Returns the number of bytes written."""
    def finish(self) -> None:
        """Finish the upload and stage the object on the branch."""
    def abort(self) -> None:
        """Abort the upload without staging any partial object."""
    def close(self) -> None:
        """Alias for `finish()`."""
    def __enter__(self) -> ObjectWriter: ...
    def __exit__(self, exc_type: object, exc_val: object, exc_tb: object) -> bool: ...

class RunBranch:
    """Context manager returned by `Repository.run_branch`.

    Entering creates the branch and yields its name (`str`). On clean exit,
    uncommitted changes are committed, then merged into `merge_into` (if set),
    and the branch is deleted (if `delete_on_merge=True`). If the block raises
    (including `KeyboardInterrupt`), the branch is deleted when
    `delete_on_error=True` **only if no commits were made on it**; if commits
    already exist on the branch, it is preserved so committed work is never
    lost. Likewise, if `merge` itself fails (for example `ConflictError`), the
    committed branch is kept."""

    @property
    def name(self) -> str:
        """Name of the run branch."""
    @property
    def source(self) -> str:
        """Ref the run branch is created from."""
    @property
    def merge_into(self) -> str | None:
        """Destination branch to merge into on clean exit, or `None`."""
    @property
    def commit_id(self) -> str | None:
        """Commit id created on exit for uncommitted changes, or `None`."""
    @property
    def merge_commit_id(self) -> str | None:
        """Merge commit id created on `merge_into`, or `None`."""
    def __enter__(self) -> str: ...
    def __exit__(self, exc_type: object, exc_val: object, exc_tb: object) -> bool: ...

class Rows:
    """Rows of a table, exported through the Arrow `PyCapsule` interface: pass
    it to `polars.DataFrame(...)`, `pyarrow.table(...)` or `DuckDB`, or call
    `to_pylist()`."""

    @property
    def columns(self) -> list[str]:
        """Column names."""
    def __len__(self) -> int: ...
    def __bool__(self) -> bool: ...
    def __iter__(self) -> Iterator[dict[str, object]]: ...
    def to_pylist(self) -> list[dict[str, object]]:
        """The rows as a list of dicts of native Python values: `datetime`
        objects for dates and timestamps, `bytes`, `decimal.Decimal`, nested
        lists and dicts. Timestamps with a time zone are aware datetimes in
        UTC, `float` keeps NaN and infinity, and maps become lists of
        `(key, value)` tuples."""
    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...

class TableReader:
    """One tabular file (or concatenated Parquet files), read at a commit: pass it
    to `polars.DataFrame(...)`, `pyarrow.table(...)`, `duckdb.from_arrow(...)`
    or anything else that takes an Arrow stream (`__arrow_c_stream__`). Its
    rows stream from storage as the consumer reads them, so it can be consumed
    once."""

    @property
    def columns(self) -> list[str]:
        """Column names, in order."""
    @property
    def commit(self) -> str:
        """The commit the file is read at."""
    def __arrow_c_schema__(self) -> object: ...
    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...

class RowDiff:
    """The result of `Repository.diff_rows`: rows only in the old version
    (`removed`) and only in the new one (`added`), as multisets."""

    @property
    def columns(self) -> list[str]:
        """Column names (both sides have the same columns)."""
    @property
    def removed(self) -> Rows:
        """Rows only in the old version."""
    @property
    def added(self) -> Rows:
        """Rows only in the new version."""
    def __bool__(self) -> bool: ...

class Repository:
    """A ledge repository: Git-style branches, commits and merges over object storage.

    Embedded (`in_memory`, `local`, `s3`, `azure`) or served by ledge-server (`connect`);
    the methods are the same."""

    @staticmethod
    def local(
        path: str | os.PathLike[str],
        prefix: str = "",
        *,
        create: bool = False,
        default_branch: str = "main",
        committer: str = "ledgers",
    ) -> Repository:
        """Open (or, with `create=True`, create) a repository in a local directory.

        Safe for several processes on one host; not for network filesystems."""
    @staticmethod
    def connect(
        url: str,
        repo: str,
        *,
        token: str | None = None,
        token_file: str | os.PathLike[str] | None = None,
        access_key_id: str | None = None,
        secret: str | None = None,
        create: bool = False,
        default_branch: str = "main",
        direct: Literal["auto", "always", "never"] | None = None,
    ) -> Repository:
        """Connect to repository `repo` on a ledge-server at `url`.

        Credentials: `token` (OIDC bearer), `token_file` (re-read per request,
        e.g. a Kubernetes projected service-account token), or
        `access_key_id` + `secret` (service principal). Without arguments they
        come from `LEDGE_TOKEN`, `LEDGE_TOKEN_FILE` or
        `LEDGE_ACCESS_KEY_ID` + `LEDGE_SECRET_ACCESS_KEY`. The committer is the
        authenticated identity.

        `direct` controls direct bucket reads (design 0028): `"auto"` (default,
        or `LEDGE_DIRECT_READ_MODE`), `"always"`, or `"never"`."""
    @staticmethod
    def in_memory(default_branch: str = "main", committer: str = "ledgers") -> Repository:
        """A new, empty repository held in memory (for tests and experiments)."""
    @staticmethod
    def s3(
        bucket: str,
        prefix: str,
        *,
        create: bool = False,
        endpoint: str | None = None,
        region: str | None = None,
        access_key_id: str | None = None,
        secret_access_key: str | None = None,
        allow_http: bool = False,
        default_branch: str = "main",
        committer: str = "ledgers",
    ) -> Repository:
        """Open (or, with `create=True`, create) a repository in an S3 bucket under `prefix`.

        Unset arguments fall back to the standard `AWS_*` environment variables."""
    @staticmethod
    def azure(
        container: str,
        prefix: str,
        *,
        create: bool = False,
        account: str | None = None,
        access_key: str | None = None,
        use_emulator: bool = False,
        default_branch: str = "main",
        committer: str = "ledgers",
    ) -> Repository:
        """Open (or, with `create=True`, create) a repository in an Azure Blob
        Storage / ADLS Gen2 container under `prefix`.

        Unset arguments fall back to the standard `AZURE_*` environment
        variables: `AZURE_STORAGE_ACCOUNT_NAME`, and workload identity
        (`AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_FEDERATED_TOKEN_FILE`),
        a client secret, a SAS, a key, or managed identity.
        `use_emulator=True` targets Azurite."""
    @property
    def default_branch(self) -> str:
        """Name of the default branch."""
    def branches(self) -> list[str]:
        """Branch names, sorted."""
    def create_branch(self, name: str, source: str | None = None) -> str:
        """Create `name` at the commit `source` points to. Returns that commit id."""
    def delete_branch(self, name: str) -> None:
        """Delete a branch and its uncommitted changes."""
    def create_tag(self, name: str, reference: str) -> str:
        """Tag the commit `reference` points to."""
    def tags(self) -> dict[str, str]:
        """Tags as `{name: commit_id}`."""
    def delete_tag(self, name: str) -> None:
        """Delete a tag."""
    def resolve(self, reference: str) -> str:
        """Commit id a ref expression resolves to (`main`, `v1`, `main~2`, `abc123`…)."""
    def put(
        self,
        branch: str,
        path: str,
        data: bytes | bytearray | ArrowStreamExportable,
        *,
        content_type: str | None = None,
        metadata: dict[str, str] | None = None,
    ) -> None:
        """Write `data` to `path` on `branch` (uncommitted until `commit`).

        `data` is `bytes`, or a table (a Polars, pandas, PyArrow or DuckDB
        frame, or anything with `__arrow_c_stream__`), written like
        `write_table` with its defaults."""
    def put_file(
        self,
        branch: str,
        path: str,
        source: str | os.PathLike[str] | BinaryIO,
        *,
        content_type: str | None = None,
        metadata: dict[str, str] | None = None,
    ) -> None:
        """Stream a local file (`str` or `os.PathLike`) or readable binary
        file-like object to `path` on `branch` in constant memory (uncommitted
        until `commit`)."""
    def open_write(
        self,
        branch: str,
        path: str,
        *,
        content_type: str | None = None,
        metadata: dict[str, str] | None = None,
    ) -> ObjectWriter:
        """Open a chunked streaming writer (`ObjectWriter`) for `path` on `branch`
        (uncommitted until `commit`)."""
    def run_branch(
        self,
        name: str,
        *,
        source: str | None = None,
        merge_into: str | None = None,
        message: str | None = None,
        metadata: dict[str, str] | None = None,
        strategy: Strategy = "fail",
        author: str | None = None,
        delete_on_merge: bool = True,
        delete_on_error: bool = True,
    ) -> RunBranch:
        """Context manager for an ephemeral run branch: creates `name` from
        `source` (default: `merge_into` if set, otherwise `default_branch`),
        yields `name`, commits uncommitted changes and merges into `merge_into`
        on success, and cleans up on an exception (`delete_on_error`).

        On an exception (including `KeyboardInterrupt`), the branch is deleted
        only when no commits were made on it; if commits already exist on the
        branch, it is kept so committed work is never lost. After a successful
        merge, the run branch is deleted unless `delete_on_merge=False`. If
        `merge` fails (e.g. `ConflictError`), the committed branch is preserved."""
    def write_table(
        self,
        branch: str,
        path: str,
        data: ArrowStreamExportable,
        *,
        compression: Compression | None = None,
        compression_level: int | None = None,
        row_group_size: int | None = None,
        index: bool = False,
        strict: bool = False,
        content_type: str | None = None,
        metadata: dict[str, str] | None = None,
    ) -> None:
        """Write a table (a DataFrame) to `path` on `branch` (uncommitted until
        `commit`).

        `data` is anything that exports the Arrow `PyCapsule` interface
        (`__arrow_c_stream__`): a Polars, pandas (2.2+, or older with
        pyarrow installed), PyArrow or DuckDB table. It is streamed: one
        record batch at a time is encoded and uploaded, with the GIL released.

        The format comes from the extension: `.csv`, `.tsv`,
        `.json`/`.jsonl`/`.ndjson` (JSON lines), and Parquet for `.parquet`
        and any other path. Parquet is Snappy-compressed unless
        `compression` is `"none"`, `"gzip"`, `"lz4"`, `"zstd"` or
        `"brotli"` (with an optional `compression_level`); `row_group_size`
        sets its rows per row group.

        The same data with the same settings gives the same bytes, so writing
        it again changes nothing. Row and column order are kept as they are.

        A pandas index is dropped unless `index=True` (then it is written as
        columns). A column the format can't store is cast (a list column in
        CSV becomes JSON text) with a `TypeCoercionWarning`; `strict=True`
        raises instead. Types with no meaningful cast (unions) raise."""
    def read_table(self, reference: str, path: str, *, columns: list[str] | None = None) -> TableReader:
        """Read the table at `path` on `reference` (a branch, tag, commit id or
        expression such as `main~3`), pinned to the commit it resolves to:
        uncommitted changes on a branch are not read.

        Returns a `TableReader`: pass it to `polars.DataFrame(...)`,
        `pyarrow.table(...)` (then `.to_pandas()`), `duckdb.from_arrow(...)`
        or anything else that takes an Arrow stream. Rows stream from storage
        as they are consumed. The format comes from the extension, as for
        `write_table`. With `columns`, only those columns, in that order; for
        Parquet, only their bytes are fetched (ranged reads)."""
    def locations(self, reference: str, paths: Iterable[str], *, plain: bool = False) -> Locations:
        """Resolve `paths` on `reference` to direct-read URLs in one snapshot
        (design 0028).

        On a remote repository, batches `POST /api/v1/repos/{repo}/refs/{ref}/locations`
        in chunks of 1,000 paths, ensuring every batch resolves to the same commit
        (raising `ConcurrentUpdateError` if a branch moves between batches). With
        `plain=True`, asks for plain bucket URIs (`s3://…` / `az://…`) when enabled
        on the server.

        On an embedded repository, returns `file://` URIs for `local`, presigned
        `GET` URLs (or plain bucket URIs when `plain=True`) for `s3`/`azure`, and
        raises `LedgeError` (`direct-reads-unavailable`) for `in_memory`.

        Returns a `Locations` record whose `files` (`list[LocatedFile]`) and
        `missing` (`list[str]`) preserve input order. Presigned URLs are redacted
        in `repr()` and `str()`."""
    def scan_parquet(
        self,
        reference: str,
        path_or_prefix: str,
        *,
        plain: bool = False,
        storage_options: Mapping[str, Any] | None = None,
    ) -> Any:
        """Lazily scan one Parquet file or all Parquet files under a prefix at
        `reference` as a `polars.LazyFrame`.

        Resolves `reference` once so multi-file scans read a single consistent
        snapshot even if the branch moves before `collect()`. When direct reads
        are available (embedded `local`/`s3`/`azure`, or a `ledge-server` with
        direct reads enabled), passes the resolved URLs directly to
        `polars.scan_parquet(..., glob=False, hive_partitioning=False)` for
        native Rust projection, predicate pushdown, and HTTP `Range` row-group
        pruning.

        When direct reads are unavailable (`in_memory`, a server without direct
        reads, or `direct="never"`), falls back to a Polars IO plugin backed by
        `ledge-rs-tables` streaming reads, pushing column projection and row
        limits down to Rust (`storage_options` only applies to direct-read URLs).
        With `plain=True`, requests plain bucket URIs (`s3://…` / `az://…`) and
        never falls back silently if disabled."""
    def scan_duckdb(
        self,
        reference: str,
        path_or_prefix: str,
        *,
        connection: Any | None = None,
        plain: bool = False,
    ) -> Any:
        """Lazily scan one Parquet file or all Parquet files under a prefix at
        `reference` as a `duckdb.DuckDBPyRelation`.

        Resolves `reference` once for snapshot isolation. Uses direct-read URLs
        via `connection.read_parquet(urls)` when available (defaulting to the
        `duckdb` module), and falls back to `connection.from_arrow(...)` over
        `ledge-rs-tables` streaming reads otherwise."""
    def stat(self, reference: str, path: str) -> ObjectStat | None:
        """Metadata of `path` on `reference` as an `ObjectStat`, or `None`."""
    def reset(self, branch: str, *, prefix: str | None = None, path: str | None = None) -> None:
        """Discard uncommitted changes on `branch`: all, those under `prefix`, or one `path`."""
    def reset_hard(self, branch: str, to: str) -> str:
        """Point `branch` at `to` and discard its uncommitted changes (git `reset --hard`)."""
    def revert(self, branch: str, reference: str, parent: int | None = None, *, author: str | None = None) -> str:
        """New commit on `branch` undoing `reference` (git `revert`; `parent` is git's `-m`)."""
    def protected_branches(self) -> list[str]:
        """Protected-branch patterns (they accept only merges)."""
    def set_protected_branches(self, patterns: list[str]) -> None:
        """Replace the protected-branch patterns (`*` and `?` globs)."""
    @overload
    def delete(self, branch: str, path: str, *, recursive: Literal[False] = False) -> None: ...
    @overload
    def delete(self, branch: str, path: str, *, recursive: Literal[True]) -> int: ...
    # The general signature after the overloads documents the method (the
    # docs site's Griffe skips overloads without one); type checkers use the
    # overloads above for calls.
    def delete(self, branch: str, path: str, *, recursive: bool = False) -> int | None:
        """Delete `path` on `branch` (uncommitted until `commit`). With
        `recursive=True`, delete every path under the directory `path` and
        return how many (0 if none)."""
    def copy(
        self, branch: str, src: str, dst: str, *, source_ref: str | None = None, recursive: bool = False
    ) -> int:
        """Copy `src` to `dst` on `branch` without copying bytes (uncommitted).
        `source_ref` reads the source elsewhere (e.g. `"main~3"`);
        `recursive` copies a directory. Returns how many paths were copied."""
    def move(self, branch: str, src: str, dst: str, *, recursive: bool = False) -> int:
        """Move (rename) `src` to `dst` on `branch` without copying bytes
        (uncommitted). Returns how many paths moved."""
    def get(self, reference: str, path: str, start: int | None = None, end: int | None = None) -> bytes | None:
        """Bytes at `path` on `reference` (a branch includes uncommitted changes), or `None`.

        With `start` and/or `end`, only that part is fetched: the result is
        `get(reference, path)[start:end]` without downloading the rest. A
        negative `start` (without `end`) counts from the end of the object."""
    @overload
    def list(
        self, reference: str, prefix: str = "", *, recursive: bool = True, detail: Literal[False] = False
    ) -> list[str]: ...
    @overload
    def list(
        self, reference: str, prefix: str = "", *, recursive: bool = True, detail: Literal[True]
    ) -> list[ListEntry]: ...
    def list(
        self, reference: str, prefix: str = "", *, recursive: bool = True, detail: bool = False
    ) -> list[str] | list[ListEntry]:
        """Paths under `prefix` on `reference`, sorted. With `recursive=False`,
        only the directory `prefix`: its files and its sub-directories (which
        end in `/`). With `detail=True`, `ListEntry` records instead of paths:
        `path`, `type` (`"file"` or `"directory"`) and, for files, `size`,
        `checksum`, `content_type`, `mtime_ms`, `mtime`, `metadata` and
        `address`."""
    @overload
    def list_iter(
        self,
        reference: str,
        prefix: str = "",
        *,
        recursive: bool = True,
        detail: Literal[False] = False,
        page_size: int = 1000,
    ) -> Iterator[str]: ...
    @overload
    def list_iter(
        self,
        reference: str,
        prefix: str = "",
        *,
        recursive: bool = True,
        detail: Literal[True],
        page_size: int = 1000,
    ) -> Iterator[ListEntry]: ...
    def list_iter(
        self,
        reference: str,
        prefix: str = "",
        *,
        recursive: bool = True,
        detail: bool = False,
        page_size: int = 1000,
    ) -> Iterator[str] | Iterator[ListEntry]:
        """Lazily iterate over paths under `prefix` on `reference`, one page at a
        time (releasing the GIL for each page fetch).

        With `recursive=False`, yields only the directory `prefix`: its files
        and sub-directories (ending in `/`). With `detail=True`, yields
        `ListEntry` records instead of paths. Pages of a branch can come from
        different commits if it moves in between; pass `repo.resolve(branch)`
        to pin them."""
    def commit(
        self, branch: str, message: str, metadata: dict[str, str] | None = None, *, author: str | None = None
    ) -> str:
        """Commit uncommitted changes on `branch`. Returns the commit id."""
    def commit_files(
        self,
        branch: str,
        files: dict[str, bytes | bytearray | ArrowStreamExportable | None],
        message: str,
        metadata: dict[str, str] | None = None,
        *,
        author: str | None = None,
    ) -> str:
        """Upload `files` and commit them to `branch` in one atomic step,
        bypassing staging. A value is `bytes`, a table (written like
        `write_table` with its defaults, by the path's extension), or `None`
        to delete the path. Returns the commit id."""
    def merge(
        self, source: str, dest: str, strategy: Strategy = "fail", message: str = "", *, author: str | None = None
    ) -> str:
        """Merge `source` into branch `dest`. `strategy`: 'fail', 'source-wins' or 'dest-wins'."""
    @overload
    def diff(self, left: str, right: str, *, detail: Literal[False] = False) -> list[tuple[str, ChangeKind]]: ...
    @overload
    def diff(self, left: str, right: str, *, detail: Literal[True]) -> list[Change]: ...
    def diff(
        self, left: str, right: str, *, detail: bool = False
    ) -> list[tuple[str, ChangeKind]] | list[Change]:
        """Committed differences between two refs: list of
        `(path, 'added'|'removed'|'changed')`, or with `detail=True`, list of
        `Change` records carrying `before` and `after` `ObjectStat` entries."""
    @overload
    def diff_iter(
        self, left: str, right: str, *, detail: Literal[False] = False, page_size: int = 1000
    ) -> Iterator[tuple[str, ChangeKind]]: ...
    @overload
    def diff_iter(
        self, left: str, right: str, *, detail: Literal[True], page_size: int = 1000
    ) -> Iterator[Change]: ...
    def diff_iter(
        self, left: str, right: str, *, detail: bool = False, page_size: int = 1000
    ) -> Iterator[tuple[str, ChangeKind]] | Iterator[Change]:
        """Lazily iterate over committed differences between two refs, one page at
        a time (releasing the GIL for each page fetch).

        Resolves `left` and `right` once on the first page fetch so every page
        belongs to the same pair of commits. Yields `(path, kind)` tuples, or
        `Change` records with `detail=True`."""
    def diff_rows(self, left: str, right: str, path: str) -> RowDiff:
        """Row-level diff of a tabular file (CSV, TSV, Parquet, JSON lines)
        between the commits `left` and `right` point at: the rows only in
        `left` (`removed`) and only in `right` (`added`), as multisets."""
    @overload
    def uncommitted(self, branch: str, *, detail: Literal[False] = False) -> list[tuple[str, ChangeKind]]: ...
    @overload
    def uncommitted(self, branch: str, *, detail: Literal[True]) -> list[Change]: ...
    def uncommitted(
        self, branch: str, *, detail: bool = False
    ) -> list[tuple[str, ChangeKind]] | list[Change]:
        """Uncommitted changes on `branch`: list of `(path, kind)`, or with
        `detail=True`, list of `Change` records carrying `before` and `after`
        `ObjectStat` entries."""
    def log(self, reference: str, limit: int = 100, *, path: str | None = None) -> list[CommitInfo]:
        """First-parent history: list of `CommitInfo` records (`id`, `message`,
        `parents`, `committer`, `author`, `committed_at`, `time_ms`, `metadata`).
        With `path`, only the commits that changed it (a file, and the directory
        `path/`; with a trailing `/`, only the directory)."""
    def gc(self, *, grace_seconds: float = 86400.0, dry_run: bool = True) -> GcReport:
        """Delete unreferenced data objects and staging tokens older than
        `grace_seconds`. A dry run (the default) only reports. Returns a
        `GcReport`."""
    def fsck(self, *, verify_data: Literal["none", "all"] = "none", sample: float | None = None) -> FsckReport:
        """Check integrity: refs, commits, tree nodes, uncommitted records and
        data (read-only). `verify_data="all"` also re-hashes every data
        object; `sample=0.01` re-hashes a random 1%. Returns an `FsckReport`;
        `report.problems` is empty when all is well."""
    def verify_signatures(self, reference: str | None = None) -> SignatureReport:
        """Check the commit signatures in the history of `reference` (ADR 0009)
        against the keys the server (or this repository) trusts. Returns a
        `SignatureReport`; `report.problems` is empty when all is well."""

class Catalog:
    """Many repositories under one storage root (`<root>/repos/<name>/`), or on
    one ledge-server. Use one repository per layer or domain, e.g. `bronze`,
    `silver` and `gold`.

    The embedded layout is the one ledge-server uses, so
    `ledge-server --storage <dir>` can serve a catalog created here."""

    @staticmethod
    def in_memory(*, committer: str = "ledgers") -> Catalog:
        """A new, empty catalog held in memory (for tests and experiments)."""
    @staticmethod
    def local(path: str | os.PathLike[str], *, committer: str = "ledgers") -> Catalog:
        """A catalog in a local directory (created if missing)."""
    @staticmethod
    def s3(
        bucket: str,
        prefix: str = "",
        *,
        endpoint: str | None = None,
        region: str | None = None,
        access_key_id: str | None = None,
        secret_access_key: str | None = None,
        allow_http: bool = False,
        committer: str = "ledgers",
    ) -> Catalog:
        """A catalog in an S3 bucket under `prefix`.

        Unset arguments fall back to the standard `AWS_*` environment variables."""
    @staticmethod
    def azure(
        container: str,
        prefix: str = "",
        *,
        account: str | None = None,
        access_key: str | None = None,
        use_emulator: bool = False,
        committer: str = "ledgers",
    ) -> Catalog:
        """A catalog in an Azure Blob Storage / ADLS Gen2 container under `prefix`.

        Unset arguments fall back to the standard `AZURE_*` environment
        variables (see `Repository.azure`)."""
    @staticmethod
    def connect(
        url: str,
        *,
        token: str | None = None,
        token_file: str | os.PathLike[str] | None = None,
        access_key_id: str | None = None,
        secret: str | None = None,
        direct: Literal["auto", "always", "never"] | None = None,
    ) -> Catalog:
        """The repositories on the ledge-server at `url` (credentials and `direct`
        as in `Repository.connect`)."""
    def repos(self) -> list[str]:
        """Repository names, sorted."""
    def create_repo(self, name: str, *, default_branch: str = "main") -> Repository:
        """Create repository `name` ([a-z0-9-], 3-63 chars)."""
    def repo(self, name: str) -> Repository:
        """Open repository `name`."""
    def delete_repo(self, name: str) -> None:
        """Delete repository `name` and all its data. Irreversible."""
    def __contains__(self, name: str) -> bool: ...
    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[str]: ...
    def __getitem__(self, name: str) -> Repository:
        """Like `repo(name)`; a missing repository raises `KeyError`."""
