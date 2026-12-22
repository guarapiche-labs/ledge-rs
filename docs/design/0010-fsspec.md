# `ledge://` for Python data tools (fsspec)

- **Status:** Implemented
- **Date:** 2026-12-19
- **Crates:** `ledge-rs-py` (`ledgers.fs`, `Repository.list(detail=True)`)

## Problem

Most Python data tools read and write through [fsspec](https://filesystem-spec.readthedocs.io/): pandas, Dask, PyArrow datasets, DuckDB's Python client, and Polars through file objects. Without a filesystem, every pipeline has to handle bytes itself (`repo.get`, `repo.put`). A `ledge://` protocol lets them use ledge as they would S3 (#99).

## Design

### Paths

`ledge://<repo>/<ref>/<path>`. Repository and branch names can't contain `/` (`[a-z0-9-]` and `[A-Za-z0-9._-]`), so the first two segments are unambiguous.
- **Reads** accept any ref expression: a branch, a tag, a commit id or prefix, `main~3`. A branch includes its uncommitted changes, as everywhere in ledge, so a step reads its own writes.
- **Writes** go to a **branch** and are **staged** (uncommitted). `LedgeFileSystem.commit("ledge://<repo>/<branch>", message)` commits them as one commit, so a run's outputs land atomically. With `auto_commit=True`, every write, delete, copy and move is committed immediately (simple, but one commit per file).
- The levels above a file are directories: `ledge://` lists repositories, `ledge://<repo>` lists branches and tags, `ledge://<repo>/<ref>` is the root of that ref.

### Where the repositories are

The filesystem wraps a `ledgers.Catalog`, so every backend works:
- `catalog=` any `Catalog` (local, S3, Azure, server);
- `location=` a local directory or an `http(s)://` ledge-server URL (with `token`, `token_file` or `access_key_id` + `secret`);
- the `LEDGE_CATALOG` environment variable, read like `location`.

`s3://` and `az://` locations need their credentials and options, so they are passed as a `Catalog` rather than parsed here.

fsspec caches filesystem instances by their arguments' `repr`, which can't tell two `Catalog` objects apart, so instances are not cached (`cachable = False`). Creating one is cheap.

### Operations

| fsspec | ledge |
| --- | --- |
| `ls`, `info`, `find`, `glob`, `exists`, `isdir` | `Repository.list(ref, prefix, recursive=False, detail=True)` (new: one call returns sizes and types, no `stat` per file) and `stat` |
| `open(..., "rb")` | committed objects: ranged `get(commit, path, start, end)` per block (fsspec's read-ahead cache), pinned to the commit the ref pointed to at open; objects uncommitted on a branch: one whole `get`, then reads are served from memory |
| `cat`, `cat_file(start, end)` | `get`, ranged when the range can be expressed (non-negative bounds, or a negative start alone); otherwise the whole object, sliced |
| `open(..., "wb")`, `pipe` | buffered, then one `put` on close (objects are written whole) |
| `rm` (`recursive=True` for directories) | `delete` (recursive deletes are one call, design 0006) |
| `cp` | metadata-only `copy` within a repository, also from another ref (`source_ref`); across repositories, a read and a write |
| `mv` | metadata-only `move` on one branch; otherwise copy, then delete |
| `mkdir`, `makedirs`, `rmdir` | no-ops: ledge has no empty directories (design 0006) |
| `modified`, `ukey` | `mtime_ms`, `checksum` |

Modes are `rb` and `wb`; appending isn't supported (objects are immutable versions).

**Ranged, pinned reads (#118).** Opening a file for reading resolves its ref to a commit and checks that the object there is the one `info` returned (same checksum and size). If it is, each block is fetched with a ranged `get` **from that commit id**, so a reader of a Parquet file fetches the footer and the row groups it needs, and every range comes from the same version even if the branch moves while the file is open. If the object is uncommitted on the branch (the commit has another version, or none), the file is fetched whole, once, as before. Uncommitted bytes have no immutable name to pin ranges to.

### Registration and packaging

- `ledgers.fs.LedgeFileSystem` is registered for `ledge` through the `fsspec.specs` **entry point**, so `fsspec.open("ledge://…")` and pandas' `storage_options` find it without an import.
- `fsspec` is an optional extra: `pip install "ledge-rs-py[fsspec]"`. Importing `ledgers` doesn't import fsspec.
- Tests run against both backends (local directory, ledge-server). Polars and pandas are exercised: Polars through file objects, because Polars 2's native readers don't dispatch custom fsspec protocols, and pandas with URLs (`read_csv`, `to_parquet`, `read_parquet`). The `interop` dependency group (pandas, pyarrow) is installed in CI for that.

## Alternatives considered

- **An S3 gateway (#53)** would cover every tool, including non-Python ones, but needs a server and request signing. fsspec is pure Python on top of the existing bindings, works embedded too, and doesn't preclude the gateway.
- **Committing on every close by default:** pipelines usually write several files per step and want one commit, so staging is the default and `auto_commit` is opt-in.
- **Caching instances with a token from the catalog's identity:** possible, but there's no stable identity for in-memory catalogs, and instances are cheap.

## Sources

- fsspec's documentation (<https://filesystem-spec.readthedocs.io/>, accessed 2026-12-19): `AbstractFileSystem`/`AbstractBufferedFile` and entry-point registration.
- No lakeFS material. (lakeFS has its own third-party fsspec implementation, `lakefs-spec`; it is outside the clean-room wall, but it was not consulted for this design.)

- [x] I did not consult lakeFS source code (any version) for this design.
