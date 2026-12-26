"""An fsspec filesystem for ledge: ``ledge://<repo>/<ref>/<path>``.

pandas, Polars, PyArrow, DuckDB and most other Python data tools read and
write through fsspec, so this makes ledge usable from them without download
or upload code (design note 0010)::

    import polars as pl
    opts = {"location": "/data/lake"}            # or "https://ledge.example.com", or {"catalog": cat}
    df = pl.read_csv("ledge://silver/main/customers.csv", storage_options=opts)

    fs = LedgeFileSystem(**opts)
    with fs.open("ledge://silver/run-42/out/customers.csv", "wb") as f:
        df.write_csv(f)                          # staged on branch run-42 (uncommitted)
    fs.commit("ledge://silver/run-42", "run 42 outputs")

Paths are ``<repo>/<ref>/<path>``. ``<ref>`` is any ref expression for
reads (a branch, a tag, a commit id, ``main~3``); writes go to a branch and
are **uncommitted** until :meth:`LedgeFileSystem.commit`, or committed after
every write with ``auto_commit=True``. A branch shows its uncommitted
changes, as everywhere in ledge.

The filesystem is registered for the ``ledge`` protocol through the
``fsspec.specs`` entry point. It needs the ``fsspec`` extra:
``pip install "ledge-rs-py[fsspec]"``.
"""

from __future__ import annotations

import datetime
import io
import os
from typing import Any

from fsspec.spec import AbstractBufferedFile, AbstractFileSystem

import ledgers

__all__ = ["LedgeFileSystem"]


class LedgeFileSystem(AbstractFileSystem):
    """ledge repositories as a filesystem: ``ledge://<repo>/<ref>/<path>``.

    Where the repositories live, in order:

    - ``catalog``: a :class:`ledgers.Catalog` (any backend: local, S3, Azure, server);
    - ``location``: a local directory, or an ``http(s)://`` ledge-server URL
      (with ``token``, ``token_file`` or ``access_key_id`` + ``secret``);
    - the ``LEDGE_CATALOG`` environment variable, read like ``location``.

    ``auto_commit=True`` commits after every write, move or delete, with
    ``commit_message`` (default: a description of the change).
    """

    protocol = ("ledge",)
    root_marker = ""
    # Instances hold a Catalog object; fsspec's instance cache keys on the
    # arguments' repr, which can't tell two catalogs apart.
    cachable = False

    def __init__(
        self,
        catalog: ledgers.Catalog | None = None,
        location: str | os.PathLike[str] | None = None,
        *,
        token: str | None = None,
        token_file: str | None = None,
        access_key_id: str | None = None,
        secret: str | None = None,
        auto_commit: bool = False,
        commit_message: str | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(**kwargs)
        if catalog is None:
            loc = location if location is not None else os.environ.get("LEDGE_CATALOG")
            if not loc:
                raise ValueError("ledge:// needs a catalog, a location, or LEDGE_CATALOG")
            loc = os.fspath(loc)
            if loc.startswith(("http://", "https://")):
                catalog = ledgers.Catalog.connect(
                    loc, token=token, token_file=token_file, access_key_id=access_key_id, secret=secret
                )
            elif "://" in loc:
                raise ValueError(f"{loc}: for object storage, pass catalog=ledgers.Catalog.s3(...) or .azure(...)")
            else:
                catalog = ledgers.Catalog.local(loc)
        self.catalog = catalog
        self.auto_commit = auto_commit
        self.commit_message = commit_message
        self._repos: dict[str, ledgers.Repository] = {}

    # ---- paths -----------------------------------------------------------

    @classmethod
    def _strip_protocol(cls, path: Any) -> Any:
        if isinstance(path, list):
            return [cls._strip_protocol(p) for p in path]
        path = os.fspath(path)
        if path.startswith("ledge://"):
            path = path[len("ledge://") :]
        elif path.startswith("ledge:"):
            path = path[len("ledge:") :]
        return path.strip("/")

    def _split(self, path: str) -> tuple[str, str, str]:
        """``(repo, ref, key)``; trailing parts may be empty."""
        parts = self._strip_protocol(path).split("/", 2)
        parts += [""] * (3 - len(parts))
        return parts[0], parts[1], parts[2]

    def _repo(self, name: str) -> ledgers.Repository:
        if name not in self._repos:
            try:
                self._repos[name] = self.catalog.repo(name)
            except ledgers.NotFoundError as e:
                raise FileNotFoundError(name) from e
        return self._repos[name]

    def _file(self, path: str) -> tuple[ledgers.Repository, str, str]:
        repo, ref, key = self._split(path)
        if not (repo and ref and key):
            raise IsADirectoryError(path)
        return self._repo(repo), ref, key

    # ---- reads -----------------------------------------------------------

    def ls(self, path: str, detail: bool = True, **kwargs: Any) -> list[Any]:
        repo, ref, key = self._split(path)
        if not repo:
            names = [(n, "directory", 0) for n in self.catalog.repos()]
            entries = [{"name": n, "type": t, "size": s} for n, t, s in names]
        elif not ref:
            r = self._repo(repo)
            refs = sorted(set(r.branches()) | set(r.tags()))
            entries = [{"name": f"{repo}/{x}", "type": "directory", "size": 0} for x in refs]
        else:
            r = self._repo(repo)
            try:
                items = r.list(ref, f"{key}/" if key else "", recursive=False, detail=True)
            except ledgers.NotFoundError as e:
                raise FileNotFoundError(path) from e
            if not items and key:
                info = self._file_info(r, repo, ref, key)
                if info is None:
                    raise FileNotFoundError(path)
                entries = [info]
            else:
                entries = [self._entry(repo, ref, it) for it in items]
        return entries if detail else [e["name"] for e in entries]

    def info(self, path: str, **kwargs: Any) -> dict[str, Any]:
        repo, ref, key = self._split(path)
        name = "/".join(p for p in (repo, ref, key) if p)
        if not repo:
            return {"name": "", "type": "directory", "size": 0}
        r = self._repo(repo)
        if not ref:
            return {"name": name, "type": "directory", "size": 0}
        try:
            if not key:
                r.resolve(ref)
                return {"name": name, "type": "directory", "size": 0}
            info = self._file_info(r, repo, ref, key)
            if info is not None:
                return info
            if r.list(ref, f"{key}/", recursive=False):
                return {"name": name, "type": "directory", "size": 0}
        except ledgers.NotFoundError as e:
            raise FileNotFoundError(path) from e
        raise FileNotFoundError(path)

    def _file_info(self, r: ledgers.Repository, repo: str, ref: str, key: str) -> dict[str, Any] | None:
        st = r.stat(ref, key)
        if st is None:
            return None
        return self._entry(repo, ref, {**st, "type": "file"})

    @staticmethod
    def _entry(repo: str, ref: str, it: Any) -> dict[str, Any]:
        out = {
            "name": f"{repo}/{ref}/{it['path'].rstrip('/')}",
            "type": it["type"],
            "size": it.get("size", 0),
        }
        for k in ("checksum", "content_type", "mtime_ms", "metadata"):
            if k in it:
                out[k] = it[k]
        return out

    def cat_file(self, path: str, start: int | None = None, end: int | None = None, **kwargs: Any) -> bytes:
        r, ref, key = self._file(path)
        ranged = (start is not None or end is not None) and (end is None or end >= 0) and (
            start is None or start >= 0 or end is None
        )
        try:
            # a range ledge can express is fetched as a range; anything else is sliced
            data = r.get(ref, key, start, end) if ranged else r.get(ref, key)
        except ledgers.NotFoundError as e:
            raise FileNotFoundError(path) from e
        if data is None:
            raise FileNotFoundError(path)
        if ranged or (start is None and end is None):
            return data
        return data[start:end]

    def modified(self, path: str) -> datetime.datetime:
        info = self.info(path)
        if "mtime_ms" not in info:
            raise IsADirectoryError(path)
        return datetime.datetime.fromtimestamp(info["mtime_ms"] / 1000, tz=datetime.UTC)

    def created(self, path: str) -> datetime.datetime:
        return self.modified(path)

    def ukey(self, path: str) -> str:
        return self.info(path).get("checksum") or super().ukey(path)

    def _open(
        self,
        path: str,
        mode: str = "rb",
        block_size: int | str | None = None,
        autocommit: bool = True,
        cache_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> LedgeFile:
        if mode not in ("rb", "wb"):
            raise ValueError(f"ledge:// supports 'rb' and 'wb', not {mode!r}")
        return LedgeFile(self, path, mode, block_size=block_size, cache_options=cache_options, **kwargs)

    # ---- writes ----------------------------------------------------------

    def _changed(self, r: ledgers.Repository, branch: str, what: str) -> None:
        if self.auto_commit:
            try:
                r.commit(branch, self.commit_message or what)
            except ledgers.NoChangesError:
                pass

    def pipe_file(self, path: str, value: bytes, mode: str = "overwrite", **kwargs: Any) -> None:
        r, ref, key = self._file(path)
        r.put(ref, key, bytes(value))
        self._changed(r, ref, f"Write {key}")

    def rm_file(self, path: str) -> None:
        r, ref, key = self._file(path)
        r.delete(ref, key)
        self._changed(r, ref, f"Delete {key}")

    def rm(self, path: Any, recursive: bool = False, maxdepth: int | None = None) -> None:
        for p in path if isinstance(path, list) else [path]:
            r, ref, key = self._file(p)
            if r.stat(ref, key) is not None:
                r.delete(ref, key)
            elif r.list(ref, f"{key}/", recursive=False):
                if not recursive:
                    raise IsADirectoryError(p)
                r.delete(ref, key, recursive=True)
            else:
                raise FileNotFoundError(p)
            self._changed(r, ref, f"Delete {key}")

    def cp_file(self, path1: str, path2: str, **kwargs: Any) -> None:
        repo1, ref1, key1 = self._split(path1)
        r2, ref2, key2 = self._file(path2)
        if repo1 == self._split(path2)[0]:
            # metadata-only: no bytes are copied (design 0006)
            r2.copy(ref2, key1, key2, source_ref=None if ref1 == ref2 else ref1)
        else:
            r2.put(ref2, key2, self.cat_file(path1))
        self._changed(r2, ref2, f"Copy {key1} to {key2}")

    def mv(self, path1: str, path2: str, recursive: bool = False, maxdepth: int | None = None, **kwargs: Any) -> None:
        repo1, ref1, key1 = self._split(path1)
        repo2, ref2, key2 = self._split(path2)
        if repo1 == repo2 and ref1 == ref2 and key1 and key2:
            r = self._repo(repo1)
            is_dir = r.stat(ref1, key1) is None
            if is_dir and not recursive:
                raise IsADirectoryError(path1)
            r.move(ref1, key1, key2, recursive=is_dir)
            self._changed(r, ref1, f"Move {key1} to {key2}")
        else:
            super().mv(path1, path2, recursive=recursive, maxdepth=maxdepth, **kwargs)

    def mkdir(self, path: str, create_parents: bool = True, **kwargs: Any) -> None:
        """No-op: ledge has no empty directories; they appear with their first file."""

    def makedirs(self, path: str, exist_ok: bool = False) -> None:
        """No-op, as :meth:`mkdir`."""

    def rmdir(self, path: str) -> None:
        """No-op: a directory disappears with its last file."""

    def commit(self, path: str, message: str, metadata: dict[str, str] | None = None) -> str:
        """Commit the uncommitted changes on the branch ``ledge://<repo>/<branch>``; returns the commit id."""
        repo, ref, key = self._split(path)
        if not (repo and ref) or key:
            raise ValueError(f"commit needs ledge://<repo>/<branch>, got {path}")
        return self._repo(repo).commit(ref, message, metadata)


class LedgeFile(AbstractBufferedFile):
    """A file on a ref (read) or a branch (write, streamed in chunks).

    Reads of a committed object are **ranged**: only the blocks a reader
    touches are fetched (fsspec's read-ahead cache), so reading a Parquet
    footer and a few row groups doesn't download the whole file. They are
    pinned to the commit the ref pointed to when the file was opened, so
    every range comes from the same version even if the branch moves.
    An object that is uncommitted on a branch is fetched whole, once, and
    every range is served from memory.

    Writes stream in 8 MiB chunks through :meth:`ledgers.Repository.open_write`
    in constant memory rather than buffering the entire file before close.
    Exiting a ``with`` block on an exception discards the upload without
    staging a partial file.
    """

    WRITE_BLOCK_SIZE = 8 * 1024 * 1024

    def __init__(
        self,
        fs: LedgeFileSystem,
        path: str,
        mode: str = "rb",
        block_size: int | str | None = None,
        cache_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> None:
        self._data: bytes | None = None
        self._pinned: str | None = None
        self._writer: ledgers.ObjectWriter | None = None
        self._branch: str = ""
        default_block = self.WRITE_BLOCK_SIZE if mode == "wb" else "default"
        super().__init__(
            fs, path, mode=mode, block_size=block_size or default_block, cache_options=cache_options, **kwargs
        )
        if mode == "rb":
            self._r, ref, self._key = fs._file(self.path)
            self._pinned = self._pin(ref)
        else:
            self._r, self._branch, self._key = fs._file(self.path)

    def _pin(self, ref: str) -> str | None:
        """The commit to read ranges from, if the opened bytes are committed there."""
        try:
            commit = self._r.resolve(ref)
            st = self._r.stat(commit, self._key)
        except ledgers.NotFoundError:
            return None
        if st is None or st["checksum"] != self.details.get("checksum") or st["size"] != self.size:
            return None  # uncommitted on the branch, or the branch moved since info()
        return commit

    def _fetch_range(self, start: int, end: int) -> bytes:
        if self._pinned is not None:
            if end <= start:
                return b""
            data = self._r.get(self._pinned, self._key, start, end)
            if data is None:
                raise FileNotFoundError(self.path)
            return data
        if self._data is None:
            self._data = self.fs.cat_file(self.path)
        return self._data[start:end]

    def _initiate_upload(self) -> None:
        self._writer = self._r.open_write(self._branch, self._key)

    def _upload_chunk(self, final: bool = False) -> bool:
        if self._writer is None:
            self._initiate_upload()
        assert self._writer is not None
        try:
            data = self.buffer.getvalue()
            if data:
                self._writer.write(data)
            if not final:
                return True
            writer = self._writer
            self._writer = None
            writer.finish()
        except Exception:
            self.discard()
            raise
        self.fs._changed(self._r, self._branch, f"Write {self._key}")
        return True

    def discard(self) -> None:
        if self._writer is not None:
            writer = self._writer
            self._writer = None
            writer.abort()
        self.buffer = io.BytesIO()
        self.forced = True
        self.closed = True

    def __exit__(self, *args: object) -> None:
        if self.mode == "wb" and args and args[0] is not None:
            self.discard()
            return
        super().__exit__(*args)
