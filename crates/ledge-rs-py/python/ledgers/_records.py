"""Typed metadata records returned by `Repository` methods (#195 / PY-05).

Each record is an immutable `dict` subclass exposing typed read-only
attributes (including UTC-aware `datetime.datetime` timestamps) while staying
100% compatible with `dict` consumers: `pandas.DataFrame(...)`,
`polars.DataFrame(...)`, `json.dumps(...)`, `pickle`, `{**rec}`, and
subscripting (`rec["field"]`).
"""

from __future__ import annotations

import copy
import datetime as dt
from typing import Any, Literal, TypeVar

ChangeKind = Literal["added", "removed", "changed"]
EntryKind = Literal["file", "directory"]
SignatureProblemKind = Literal["signature-invalid", "commit-unsigned"]

_R = TypeVar("_R", bound="_Record")
_EPOCH_UTC = dt.datetime(1970, 1, 1, tzinfo=dt.timezone.utc)


def _utc_from_millis(ms: int) -> dt.datetime:
    return _EPOCH_UTC + dt.timedelta(milliseconds=ms)


def _unpickle_record(cls: type[_R], data: dict[str, Any]) -> _R:
    obj = dict.__new__(cls)
    dict.update(obj, data)
    return obj


def _plain(value: Any) -> Any:
    if isinstance(value, _Record):
        return value.to_dict()
    if isinstance(value, list):
        return [_plain(v) for v in value]
    if isinstance(value, dict):
        return {k: _plain(v) for k, v in value.items()}
    return value


class _Record(dict[str, Any]):
    """Shallowly immutable `dict` subclass with read-only attributes and pickle support."""

    __slots__ = ()

    @classmethod
    def _from_dict(cls: type[_R], data: dict[str, Any]) -> _R:  # noqa: PYI019
        return _unpickle_record(cls, data)

    def to_dict(self) -> dict[str, Any]:
        """Convert this record (and any nested records) into plain `dict`s."""
        return {k: _plain(v) for k, v in self.items()}

    def _readonly(self, *_args: Any, **_kwargs: Any) -> Any:
        raise TypeError(f"{type(self).__name__} is immutable")

    __init__ = _readonly
    __setitem__ = _readonly
    __delitem__ = _readonly
    pop = _readonly
    popitem = _readonly
    clear = _readonly
    update = _readonly
    setdefault = _readonly
    __ior__ = _readonly

    def __reduce__(self) -> tuple[Any, ...]:
        return (_unpickle_record, (type(self), dict(self)))

    def __copy__(self: _R) -> _R:  # noqa: PYI019
        return _unpickle_record(type(self), dict(self))

    def __deepcopy__(self: _R, memo: dict[int, Any]) -> _R:  # noqa: PYI019
        return _unpickle_record(type(self), copy.deepcopy(dict(self), memo))


class ObjectStat(_Record):
    """An object's metadata, as returned by `stat` and inside `Change`.

    `checksum` is the hex BLAKE3 of the bytes; `mtime` is when they were written
    as a UTC-aware `datetime` (with `mtime_ms` kept as Unix milliseconds in the
    underlying dict for `json.dumps`, `DataFrame`, and dict-style callers).
    """

    __slots__ = ()

    @property
    def path(self) -> str:
        return self["path"]

    @property
    def size(self) -> int:
        return self["size"]

    @property
    def checksum(self) -> str:
        return self["checksum"]

    @property
    def content_type(self) -> str | None:
        return self["content_type"]

    @property
    def mtime_ms(self) -> int:
        return self["mtime_ms"]

    @property
    def mtime(self) -> dt.datetime:
        """When the bytes were written, as a UTC-aware `datetime`."""
        return _utc_from_millis(self["mtime_ms"])

    @property
    def metadata(self) -> dict[str, str]:
        return self["metadata"]

    @property
    def address(self) -> str:
        return self["address"]

    def __repr__(self) -> str:
        return f"ObjectStat(path={self.path!r}, size={self.size}, checksum={self.checksum!r})"


class ListEntry(_Record):
    """One item returned by `list(..., detail=True)` and `list_iter(..., detail=True)`.

    Directories have only `path` and `type` (`"directory"`); file-only
    properties (`size`, `checksum`, `content_type`, `mtime_ms`, `mtime`,
    `metadata`, `address`) return `None` for directories. For files, `mtime`
    is a UTC-aware `datetime` (with `mtime_ms` kept as Unix milliseconds in
    the underlying dict).
    """

    __slots__ = ()

    @property
    def path(self) -> str:
        return self["path"]

    @property
    def type(self) -> EntryKind:
        return self["type"]

    @property
    def size(self) -> int | None:
        return self.get("size")

    @property
    def checksum(self) -> str | None:
        return self.get("checksum")

    @property
    def content_type(self) -> str | None:
        return self.get("content_type")

    @property
    def mtime_ms(self) -> int | None:
        return self.get("mtime_ms")

    @property
    def mtime(self) -> dt.datetime | None:
        """When the bytes were written, as a UTC-aware `datetime`, or `None` for directories."""
        ms = self.get("mtime_ms")
        return None if ms is None else _utc_from_millis(ms)

    @property
    def metadata(self) -> dict[str, str] | None:
        return self.get("metadata")

    @property
    def address(self) -> str | None:
        return self.get("address")

    def __repr__(self) -> str:
        if self.type == "directory":
            return f"ListEntry(path={self.path!r}, type='directory')"
        return f"ListEntry(path={self.path!r}, type='file', size={self.size}, checksum={self.checksum!r})"


class Change(_Record):
    """One path difference, as returned by `diff(..., detail=True)` and
    `uncommitted(..., detail=True)`.

    `before` is the entry on the left/base side (`None` when `kind == "added"`);
    `after` is the entry on the right/head side (`None` when `kind == "removed"`).
    """

    __slots__ = ()

    @property
    def path(self) -> str:
        return self["path"]

    @property
    def kind(self) -> ChangeKind:
        return self["kind"]

    @property
    def before(self) -> ObjectStat | None:
        return self["before"]

    @property
    def after(self) -> ObjectStat | None:
        return self["after"]

    def __repr__(self) -> str:
        return f"Change(path={self.path!r}, kind={self.kind!r})"


class CommitInfo(_Record):
    """One commit, as returned by `log` (also with `path=`, a file's history).

    `committed_at` is a UTC-aware `datetime` (with `time_ms` kept as Unix
    milliseconds in the underlying dict for `json.dumps`, `DataFrame`, and
    dict-style callers); `author` is set only when it differs from `committer`.
    """

    __slots__ = ()

    @property
    def id(self) -> str:
        return self["id"]

    @property
    def message(self) -> str:
        return self["message"]

    @property
    def parents(self) -> list[str]:
        return self["parents"]

    @property
    def committer(self) -> str:
        return self["committer"]

    @property
    def author(self) -> str | None:
        return self["author"]

    @property
    def time_ms(self) -> int:
        return self["time_ms"]

    @property
    def committed_at(self) -> dt.datetime:
        """When the commit was created, as a UTC-aware `datetime`."""
        return _utc_from_millis(self["time_ms"])

    @property
    def metadata(self) -> dict[str, str]:
        return self["metadata"]

    def __repr__(self) -> str:
        return f"CommitInfo(id={self.id!r}, message={self.message!r}, committer={self.committer!r})"


class GcReport(_Record):
    """The result of `gc`: what was found and deleted (nothing is deleted in a dry run)."""

    __slots__ = ()

    @property
    def dry_run(self) -> bool:
        return self["dry_run"]

    @property
    def roots(self) -> int:
        return self["roots"]

    @property
    def commits(self) -> int:
        return self["commits"]

    @property
    def live_data(self) -> int:
        return self["live_data"]

    @property
    def data_deleted(self) -> int:
        return self["data_deleted"]

    @property
    def data_bytes_deleted(self) -> int:
        return self["data_bytes_deleted"]

    @property
    def data_kept_young(self) -> int:
        return self["data_kept_young"]

    @property
    def tokens_deleted(self) -> int:
        return self["tokens_deleted"]

    @property
    def records_deleted(self) -> int:
        return self["records_deleted"]

    @property
    def commits_retired(self) -> int:
        return self["commits_retired"]

    def __repr__(self) -> str:
        return (
            f"GcReport(dry_run={self.dry_run}, data_deleted={self.data_deleted}, "
            f"commits_retired={self.commits_retired})"
        )


class FsckProblem(_Record):
    """One problem found by `fsck`: what kind, and where."""

    __slots__ = ()

    @property
    def kind(self) -> str:
        return self["kind"]

    @property
    def key(self) -> str:
        return self["key"]

    @property
    def detail(self) -> str:
        return self["detail"]

    def __repr__(self) -> str:
        return (
            f"FsckProblem(kind={self.kind!r}, key={self.key!r}, detail={self.detail!r})"
        )


class FsckReport(_Record):
    """The result of `fsck`: what was checked, and the problems found (empty when
    the repository is healthy).
    """

    __slots__ = ()

    @property
    def refs(self) -> int:
        return self["refs"]

    @property
    def commits(self) -> int:
        return self["commits"]

    @property
    def nodes(self) -> int:
        return self["nodes"]

    @property
    def staged_records(self) -> int:
        return self["staged_records"]

    @property
    def data_objects(self) -> int:
        return self["data_objects"]

    @property
    def data_verified(self) -> int:
        return self["data_verified"]

    @property
    def rescanned(self) -> bool:
        return self["rescanned"]

    @property
    def problems(self) -> list[FsckProblem]:
        return self["problems"]

    def __repr__(self) -> str:
        return (
            f"FsckReport(commits={self.commits}, data_objects={self.data_objects}, "
            f"problems={len(self.problems)})"
        )


class SignatureProblem(_Record):
    """One commit that failed `verify_signatures`, and why."""

    __slots__ = ()

    @property
    def commit(self) -> str:
        return self["commit"]

    @property
    def kind(self) -> SignatureProblemKind:
        return self["kind"]

    @property
    def detail(self) -> str:
        return self["detail"]

    def __repr__(self) -> str:
        return f"SignatureProblem(commit={self.commit!r}, kind={self.kind!r}, detail={self.detail!r})"


class SignatureReport(_Record):
    """The result of `verify_signatures`: how many commits were checked and signed,
    and the problems found (ADR 0009).
    """

    __slots__ = ()

    @property
    def commits(self) -> int:
        return self["commits"]

    @property
    def signed(self) -> int:
        return self["signed"]

    @property
    def verified(self) -> int:
        return self["verified"]

    @property
    def trusted_keys(self) -> int:
        return self["trusted_keys"]

    @property
    def problems(self) -> list[SignatureProblem]:
        return self["problems"]

    def __repr__(self) -> str:
        return (
            f"SignatureReport(commits={self.commits}, signed={self.signed}, "
            f"verified={self.verified}, problems={len(self.problems)})"
        )


class LocatedFile(_Record):
    """One direct-read location returned by `Repository.locations` (design 0028).

    `url` may contain a presigned bearer credential; `repr()` and `str()` redact it.
    """

    __slots__ = ()

    @property
    def path(self) -> str:
        return self["path"]

    @property
    def size(self) -> int:
        return self["size"]

    @property
    def checksum(self) -> str:
        return self["checksum"]

    @property
    def url(self) -> str:
        return self["url"]

    def __repr__(self) -> str:
        return f"LocatedFile(path={self.path!r}, size={self.size}, url='<redacted>')"


class Locations(_Record):
    """The result of `Repository.locations`: a commit-consistent batch of direct-read URLs.

    `expires_at` is a UTC-aware `datetime` for presigned URLs, or `None` for
    plain bucket URIs and `file://` paths (with `expires_at_ms` kept in the
    underlying dict as Unix milliseconds or `None`).
    """

    __slots__ = ()

    @property
    def commit(self) -> str:
        return self["commit"]

    @property
    def expires_at_ms(self) -> int | None:
        return self["expires_at_ms"]

    @property
    def expires_at(self) -> dt.datetime | None:
        """When the signed URLs expire as a UTC-aware `datetime`, or `None`."""
        ms = self["expires_at_ms"]
        return None if ms is None else _utc_from_millis(ms)

    @property
    def files(self) -> list[LocatedFile]:
        return self["files"]

    @property
    def missing(self) -> list[str]:
        return self["missing"]

    def __repr__(self) -> str:
        return (
            f"Locations(commit={self.commit!r}, files={len(self.files)}, "
            f"missing={len(self.missing)})"
        )
