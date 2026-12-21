import os
from collections.abc import Iterator
from typing import Literal, TypedDict, overload

__version__: str

class LedgeError(Exception): ...
class NotFoundError(LedgeError, FileNotFoundError): ...
class AlreadyExistsError(LedgeError, FileExistsError): ...
class InvalidArgumentError(LedgeError, ValueError): ...
class ConflictError(LedgeError):
    """`args[1]` is the list of conflicting paths."""
class ConcurrentUpdateError(LedgeError): ...
class NoChangesError(LedgeError): ...
class NothingToMergeError(LedgeError): ...
class DirtyBranchError(LedgeError): ...
class BranchProtectedError(LedgeError): ...
class AuthenticationError(LedgeError): ...
class PermissionDeniedError(LedgeError, PermissionError): ...

ChangeKind = Literal["added", "removed", "changed"]
Strategy = Literal["fail", "source-wins", "dest-wins"]

class CommitInfo(TypedDict):
    id: str
    message: str
    parents: list[str]
    committer: str
    author: str | None
    time_ms: int
    metadata: dict[str, str]

class ObjectStat(TypedDict):
    path: str
    size: int
    checksum: str
    content_type: str | None
    mtime_ms: int
    metadata: dict[str, str]
    address: str

class ListEntry(TypedDict, total=False):
    """`list(..., detail=True)`: directories have only `path` and `type`."""

    path: str
    type: Literal["file", "directory"]
    size: int
    checksum: str
    content_type: str | None
    mtime_ms: int
    metadata: dict[str, str]

class FsckProblem(TypedDict):
    kind: str
    key: str
    detail: str

class FsckReport(TypedDict):
    refs: int
    commits: int
    nodes: int
    staged_records: int
    data_objects: int
    data_verified: int
    rescanned: bool
    problems: list[FsckProblem]

class SignatureProblem(TypedDict):
    commit: str
    kind: Literal["signature-invalid", "commit-unsigned"]
    detail: str

class SignatureReport(TypedDict):
    commits: int
    signed: int
    verified: int
    trusted_keys: int
    problems: list[SignatureProblem]

class GcReport(TypedDict):
    dry_run: bool
    roots: int
    commits: int
    live_data: int
    data_deleted: int
    data_bytes_deleted: int
    data_kept_young: int
    tokens_deleted: int
    records_deleted: int

class Rows:
    """Rows of a table. Implements the Arrow PyCapsule interface, so
    `polars.DataFrame(rows)`, `pyarrow.table(rows)` and DuckDB read it directly."""

    @property
    def columns(self) -> list[str]: ...
    def __len__(self) -> int: ...
    def __bool__(self) -> bool: ...
    def __iter__(self) -> Iterator[dict[str, object]]: ...
    def to_pylist(self) -> list[dict[str, object]]:
        """Native Python values: `datetime.date`/`datetime`/`time`/`timedelta`
        (timestamps with a time zone as aware datetimes in UTC), `bytes`,
        `decimal.Decimal`, `float` (NaN and inf kept), nested lists and dicts;
        maps as lists of (key, value) tuples."""
    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...

class RowDiff:
    """Rows only in the old version (`removed`) and only in the new one (`added`), as multisets."""

    @property
    def columns(self) -> list[str]: ...
    @property
    def removed(self) -> Rows: ...
    @property
    def added(self) -> Rows: ...
    def __bool__(self) -> bool: ...

class Repository:
    @staticmethod
    def local(
        path: str | os.PathLike[str],
        prefix: str = "",
        *,
        create: bool = False,
        default_branch: str = "main",
        committer: str = "ledgers",
    ) -> Repository: ...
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
    ) -> Repository: ...
    @staticmethod
    def in_memory(default_branch: str = "main", committer: str = "ledgers") -> Repository: ...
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
    ) -> Repository: ...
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
    ) -> Repository: ...
    @property
    def default_branch(self) -> str: ...
    def branches(self) -> list[str]: ...
    def create_branch(self, name: str, source: str | None = None) -> str: ...
    def delete_branch(self, name: str) -> None: ...
    def create_tag(self, name: str, reference: str) -> str: ...
    def tags(self) -> dict[str, str]: ...
    def delete_tag(self, name: str) -> None: ...
    def resolve(self, reference: str) -> str: ...
    def put(
        self,
        branch: str,
        path: str,
        data: bytes,
        *,
        content_type: str | None = None,
        metadata: dict[str, str] | None = None,
    ) -> None: ...
    def stat(self, reference: str, path: str) -> ObjectStat | None: ...
    def reset(self, branch: str, *, prefix: str | None = None, path: str | None = None) -> None: ...
    def reset_hard(self, branch: str, to: str) -> str: ...
    def revert(self, branch: str, reference: str, parent: int | None = None, *, author: str | None = None) -> str: ...
    def protected_branches(self) -> list[str]: ...
    def set_protected_branches(self, patterns: list[str]) -> None: ...
    @overload
    def delete(self, branch: str, path: str, *, recursive: Literal[False] = False) -> None: ...
    @overload
    def delete(self, branch: str, path: str, *, recursive: Literal[True]) -> int: ...
    def copy(
        self, branch: str, src: str, dst: str, *, source_ref: str | None = None, recursive: bool = False
    ) -> int: ...
    def move(self, branch: str, src: str, dst: str, *, recursive: bool = False) -> int: ...
    def get(self, reference: str, path: str, start: int | None = None, end: int | None = None) -> bytes | None:
        """`get(ref, path)[start:end]`, fetching only that range; a negative `start` alone counts from the end."""
    @overload
    def list(
        self, reference: str, prefix: str = "", *, recursive: bool = True, detail: Literal[False] = False
    ) -> list[str]: ...
    @overload
    def list(
        self, reference: str, prefix: str = "", *, recursive: bool = True, detail: Literal[True]
    ) -> list[ListEntry]: ...
    def commit(
        self, branch: str, message: str, metadata: dict[str, str] | None = None, *, author: str | None = None
    ) -> str: ...
    def commit_files(
        self,
        branch: str,
        files: dict[str, bytes | None],
        message: str,
        metadata: dict[str, str] | None = None,
        *,
        author: str | None = None,
    ) -> str: ...
    def merge(
        self, source: str, dest: str, strategy: Strategy = "fail", message: str = "", *, author: str | None = None
    ) -> str: ...
    def diff(self, left: str, right: str) -> list[tuple[str, ChangeKind]]: ...
    def diff_rows(self, left: str, right: str, path: str) -> RowDiff: ...
    def uncommitted(self, branch: str) -> list[tuple[str, ChangeKind]]: ...
    def log(self, reference: str, limit: int = 100, *, path: str | None = None) -> list[CommitInfo]: ...
    def gc(self, *, grace_seconds: float = 86400.0, dry_run: bool = True) -> GcReport: ...
    def fsck(self, *, verify_data: Literal["none", "all"] = "none", sample: float | None = None) -> FsckReport: ...
    def verify_signatures(self, reference: str | None = None) -> SignatureReport: ...

class Catalog:
    """Many repositories under one storage root, or on one ledge-server."""

    @staticmethod
    def in_memory(*, committer: str = "ledgers") -> Catalog: ...
    @staticmethod
    def local(path: str | os.PathLike[str], *, committer: str = "ledgers") -> Catalog: ...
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
    ) -> Catalog: ...
    @staticmethod
    def azure(
        container: str,
        prefix: str = "",
        *,
        account: str | None = None,
        access_key: str | None = None,
        use_emulator: bool = False,
        committer: str = "ledgers",
    ) -> Catalog: ...
    @staticmethod
    def connect(
        url: str,
        *,
        token: str | None = None,
        token_file: str | os.PathLike[str] | None = None,
        access_key_id: str | None = None,
        secret: str | None = None,
    ) -> Catalog: ...
    def repos(self) -> list[str]: ...
    def create_repo(self, name: str, *, default_branch: str = "main") -> Repository: ...
    def repo(self, name: str) -> Repository: ...
    def delete_repo(self, name: str) -> None: ...
    def __contains__(self, name: str) -> bool: ...
    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[str]: ...
    def __getitem__(self, name: str) -> Repository:
        """Like `repo(name)`; a missing repository raises `KeyError`."""
