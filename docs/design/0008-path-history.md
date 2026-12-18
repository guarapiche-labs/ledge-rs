# Path history: which commits changed a file or directory

- **Status:** Implemented
- **Date:** 2026-12-19
- **Crates:** `ledge-rs-core` (`Repository::history`, `history_page`, `Trees::prefix_changed`, `Repo`), `ledge-rs-server`, `ledge-rs-client`, `ledge-rs-cli`, `ledge-rs-py`, `ledge-rs-ui`

## Problem

Pipelines overwrite the same paths run after run, so "which runs changed this table?" is the everyday question. The web UI answered it for one file on its history page, with its own loop over the last 200 commits. The API, the CLI and Python couldn't ask it at all (#102).

## Design

### What "changed" means

`history(ref, path, limit)` walks the **first-parent** history of `ref`, newest first, like `log`, and keeps a commit when the entries that `path` matches differ from those at its **first parent** (for a root commit: from nothing). Entries are compared by identity (`Entry::same_as`: checksum, size, content type, user metadata), so re-uploading identical bytes is not a change, as everywhere else in ledge.

This is `git log --first-parent -- <path>`:
- A **merge** counts when it brought a change to `path` in from the merged branch. The commits on that branch are not on the first-parent line, so they don't appear.
- **Uncommitted** changes are ignored, as in `log`.

### What `path` matches (pathspec)

| `path` | matches |
| --- | --- |
| `data/a.csv` | the file `data/a.csv` **and** everything under `data/a.csv/` |
| `data` | the file `data` and the directory `data/` (as in git) |
| `data/` | only the directory `data/` |
| `""` | everything: the commits that changed anything (so an empty initial commit is not listed) |

"File and directory" follows git's pathspecs. A path and a directory sharing a name is rare, but possible (design 0006), and a user typing `ledge log -- data` means the directory.

### Cost

For each commit walked:
1. Read the commit and its first parent (cached).
2. **Same tree id as the parent:** no change, and nothing else is read.
3. **File:** one lookup in each tree (`O(depth)` node reads, mostly cached because the trees share nodes).
4. **Directory:** `Trees::prefix_changed` collects the leaves covering the directory's key range in each tree. Equal leaf ids mean no change, and no leaf is read. Otherwise only those leaves are loaded and the entries inside the range are compared. (A leaf at the edge of the range may differ because of a neighbour outside it; the comparison filters to the range, so that is a false alarm at the cost of one leaf read, never a wrong answer.) Collecting leaf references reads the inner nodes, which are few and cached.

The walk continues until `limit` matches are found or history ends. A path that changes rarely in a long history costs a walk of the whole history, as in git. A per-path index is a possible follow-up (#49) if that becomes slow; nothing in the format depends on it.

### Paging and the scan budget

`history_page(ref, path, limit, max_scan)` also stops after examining `max_scan` commits, and returns `next`: the last commit examined, if the walk stopped before the root. The caller continues from `next~1`.

The HTTP API reuses the log endpoint and its cursor: `GET /repos/{repo}/refs/{ref}/log?path=...&limit=...&after=...`. With `path`, one request examines at most **10,000 commits**, so a reader can't make the server walk an unbounded history in one request. A page may therefore hold fewer than `limit` commits, even none, and still carry a `next` cursor. The Rust client (`Repo::history`) follows cursors until it has `limit` commits or `next` is absent, so callers see the same result as the embedded backend (tested in the conformance suite).

### Surfaces

- **Rust:** `Repository::history`, `Repository::history_page` (with `HistoryPage`), `Repo::history` (embedded and HTTP).
- **HTTP:** `?path=` on the log endpoint; `reader`, like `log`. No new route, so no new row in the access matrix.
- **CLI:** `ledge log [ref] [-n N] [--oneline] -- <path>`.
- **Python:** `repo.log(ref, limit=100, *, path=None)`.
- **UI:** the file history page calls `history` (the newest 100 versions) instead of its own loop. For the oldest version shown, "Diff vs previous" compares with that commit's parent.

## Alternatives considered

- **A separate endpoint** (`/history`): the result has the same shape as `log`, the same cursor and the same role; a query parameter keeps the API smaller.
- **Diff each commit against its parent and filter by prefix:** correct, but loads every changed leaf in the whole tree, not just in the directory. `prefix_changed` touches only the leaves covering the range.
- **Comparing tree ids only for `""`:** cheaper, but would list commits that re-uploaded identical bytes, unlike every other comparison in ledge.
- **Unbounded server walk:** simpler, but lets one request walk all of history.

## Sources

No external sources. The semantics follow git's documented `git log --first-parent -- <pathspec>` behavior, as commonly known; the rest is ledge's own data model (design 0001).

- [x] I did not consult lakeFS source code (any version) for this design.
