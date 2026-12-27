# Filesystem operations: copy, move, recursive delete, directory listing

- **Status:** Implemented
- **Date:** 2026-12-18
- **Crates:** `ledge-rs-core` (`Repository`, `Trees`, `Repo`), `ledge-rs-server`, `ledge-rs-client`, `ledge-rs-cli`, `ledge-rs-py`

## Problem

Paths may contain `/`, but users and pipelines also expect the basic filesystem verbs, and ledge has none of them (#98):

- **copy** a file or a whole "directory", without copying the bytes. Copying 1 GB should take milliseconds.
- **move** (rename), which is copy plus delete.
- **recursive delete** of a prefix.
- **directory listing**: the immediate children of a prefix (files and sub-directories), paginated. Today `list` is recursive only.

## Design

### Directories are prefixes

ledge stores `path -> Entry`. A **directory** is any prefix that ends in `/` and that at least one path starts with. Consequences:
- There are **no empty directories.** Deleting a directory's last file makes the directory disappear, as on S3 and in git. (Placeholder files such as `.keep` work if one is needed.)
- A path and a directory may share a name (`a` and `a/b`). That is unusual but allowed, as on S3.
- In the recursive operations, `src` and `dst` name directories. A trailing `/` is optional, so `data` and `data/` mean the same.

### Copy is metadata-only

`copy(branch, src, dst, {source_ref, recursive})` stages new entries at `dst` that point at the **same data address** as the source entries. The bytes are never read or written: a copy is one staging record per path, whatever the file size. Content type, user metadata, checksum and size are kept; `mtime` is the copy's time, as with `cp`.

- **Source:** by default `src` is read on `branch` itself, including uncommitted changes. With `source_ref`, it is read at any ref expression, for example `main~3` or a tag. This also restores an old version of a file.
- **Single path** (`recursive = false`): `src` must be a file, otherwise `NotFound` (the message suggests `recursive` if `src/` has entries). `dst` overwrites, as with `cp`.
- **Recursive:** every entry under `src/` is copied to `dst/` + the rest of its path. An empty source is `NotFound`. **`dst/` inside `src/` is refused** (`cp -r a a/b`), and so is `src == dst`.
- Records are staged concurrently (64 in flight), like any other write. Until the commit, a copy is uncommitted like a `put`, so `reset` undoes it. The commit is atomic, so readers of committed data never see half a copy.

**Garbage collection.** GC (design 0001) deletes data objects that no reachable commit and no staged record reference, and that are older than the grace period. Until now, addresses were never shared, so GC could rely on one fact: an unreferenced old object can't be referenced again. Copy breaks that, because a new record can point at an **old** address. The risk is this sequence:
1. the copy reads the source entry (address `X`);
2. the source's last reference disappears, for example the branch is deleted, or the staged source record is reset;
3. GC marks without seeing either reference, and later deletes `X`;
4. the copy's record now points at missing bytes.

Two checks close this:
- **Validate after write**, like the staging write protocol. After its records are written, the copy reads the source again and checks that it still references every copied address. If it does, any GC mark either listed the staging records after the copy's records existed (and saw them), or ran while the source still held the address. GC keeps the whole history, so a committed source stays reachable unless its branch is deleted or reset with `--hard`, and GC's ref re-check catches refs that move during its mark phase. If validation fails, the copy returns `ConcurrentUpdate` and says which paths to reset.
  - **A copy onto its own sources** (`mv a/b/ a/` with `a/b/x` and `a/b/b/x`: the second lands on the first) is staged in rounds. A path that is still waiting to be copied is not overwritten, and each round is validated before the next one overwrites its sources (#394). Other copies are one round.
- **Sources that are bare commit ids** may be unreachable already (for example, after a `reset --hard`), and GC may have collected their data. For those, the copy checks with a `HEAD` request that every data object still exists, before staging anything. Sources named through a branch or tag (`main`, `v1~2`) are reachable, so the per-file `HEAD` is skipped.

The GC module comment and design 0001 are updated: addresses may be shared, and the reasoning above is why that is still safe.

### Move

`move(branch, src, dst, recursive)`: the copy from `branch` itself (no `source_ref`), then deletes of the sources. The copies are staged **before** the deletes, so an interrupted move leaves duplicates, never a loss. The same overlap rules apply. Across branches, a move is a copy on the destination branch plus a delete on the source branch, so it isn't one operation.

### Recursive delete

`delete_prefix(branch, prefix)` stages a delete for every path under `prefix/` on `branch`, including uncommitted ones, and returns how many. An empty prefix (the whole branch) is refused, which avoids `rm -r ""` accidents; resetting to an empty commit does that job. A prefix with nothing under it deletes 0 paths. That is not an error: the operation is idempotent, which suits pipelines.

### Listing one directory

`list_dir(ref, prefix, after, limit) -> Listing { entries, prefixes, next }`. `prefix` is `""` (the root) or ends in `/`. `entries` are the files directly under `prefix`; `prefixes` are the sub-directories (full path, ending in `/`), as in S3's `ListObjectsV2` with `delimiter=/`. Pagination runs over the merged, sorted sequence of files and directories, with `after` as the cursor (exclusive; a directory cursor skips the whole directory).

**Committed tree: skip whole sub-directories.** `Trees::children` walks the leaves from `prefix`, but a sub-directory doesn't make it read the sub-directory's leaves. After it emits `prefix/d/`, it jumps to the first key ≥ `prefix/d0` (`0` is the byte after `/`) and finds that leaf by binary search over the leaf references. A directory with `n` sub-directories costs at most one leaf read per sub-directory. A flat directory costs `limit` entries' worth of leaves per page.

**Branch: overlay uncommitted changes.** Staged records under `prefix` are merged in:
- staged puts add files and directories;
- a staged delete removes a committed file. It can also empty a committed directory: that is checked (with a scan of just that directory) only for directories that contain staged deletes and no staged puts.

Each staged delete removes at most one child. So the walk fetches `limit + deletes + 1` committed children, and the merged page is exact. Staged additions beyond the last fetched committed key wait for the next page, which keeps the order total.

### API surface

| | Core / `Repo` | HTTP | CLI | Python |
| --- | --- | --- | --- | --- |
| copy | `copy(branch, src, dst, &CopyOptions)` | `POST /repos/{r}/branches/{b}/copy` `{from, to, source_ref?, recursive?}` → `{count}` | `ledge cp [-r] [--from-ref REF] <branch> <src> <dst>` | `repo.copy(branch, src, dst, *, source_ref=None, recursive=False)` |
| move | `rename(branch, src, dst, recursive)` | `POST …/branches/{b}/move` `{from, to, recursive?}` → `{count}` | `ledge mv [-r] <branch> <src> <dst>` | `repo.move(branch, src, dst, *, recursive=False)` |
| recursive delete | `delete_prefix(branch, prefix)` | `DELETE …/branches/{b}/objects?prefix=…` → `{count}` | `ledge rm -r <branch> <prefix>` | `repo.delete(branch, path, *, recursive=False)` |
| one directory | `list_dir(ref, prefix, after, limit)` | `GET …/refs/{ref}/tree?delimiter=/&prefix=…` → `{entries, prefixes, next}` | `ledge ls <ref> [prefix]` lists one level; `-R` keeps the recursive listing | `repo.list(ref, prefix, *, recursive=True)`; `recursive=False` returns one level, directories ending in `/` (still `list[str]`) |

**RBAC:** copy, move and recursive delete are writes on the branch: `writer`, and `maintainer` on protected branches, like `put`. Reading `source_ref` needs `reader`, which every writer has. Listing needs `reader`.

**`ledge ls` changes its default** to one level, as `ls` and `git ls-tree` do. Scripts that relied on the recursive output pass `-R`. Before the first release this is cheap to change. `--json` stays an array; each item gains `"type": "file"` or `"dir"` (directories have no size).

## Alternatives considered

- **Copy the bytes (server-side `CopyObject`).** This needs no GC reasoning, but takes seconds per GB (S3 also needs multipart copy above 5 GB), and it doubles storage until GC runs. The issue asks for milliseconds.
- **Directory objects (explicit `dir/` markers).** These would allow empty directories, but every write would also have to maintain the marker, and object stores and git don't do it either.
- **Copy and move straight into a commit (`commit_changes`).** It is atomic, and one tree apply instead of one record per path, but it can't mix with other uncommitted work and needs a message. It remains possible with the existing `commit_changes` API (fetch the entries, change the paths, commit). A "commit immediately" flag can be added later if large prefixes make staging too slow.
- **A reference count or "hold" object per shared address for GC.** It needs a write per copy on a GC-visible key, and doesn't remove the check-then-delete race on S3 anyway. Validate-after-write uses the same reasoning as the existing staging protocol.

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| AWS S3 API reference, `ListObjectsV2` (`delimiter`, `CommonPrefixes`, continuation) | 2026-12-18 | `prefixes` + `entries` shape; no empty directories |
| POSIX `cp`, `mv`, `rm -r`, `ls` manual pages | 2026-12-18 | CLI verbs and flags; refusing to copy a directory into itself |
| <https://docs.lakefs.io/> (concepts: objects are path → address; zero-copy) | 2026-12-18 | Confirms metadata-only copy is the expected behavior in this space; no protocol details used |

- [x] I did not consult lakeFS source code (any version) for this design.
