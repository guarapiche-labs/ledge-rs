# ledgers: Git-style version control for data lakes, from Python

`ledgers` is the Python package of [ledge-rs](https://github.com/guarapiche-labs/ledge-rs): branch, commit, diff and merge over object storage (local disk, S3 and S3-compatible stores, Azure Blob / ADLS Gen2), embedded in your process or through a `ledge-server`. The distribution is called `ledge-rs-py` (PyPI refuses `ledge-rs` as too similar to an existing project); the module is `ledgers`.

## Install

```sh
pip install "ledge-rs-py[fsspec]"     # once published (#25); the extras: fsspec, demo
```

Until the first release, build it from a checkout (needs Rust and [uv](https://docs.astral.sh/uv/)):

```sh
git clone https://github.com/guarapiche-labs/ledge-rs && cd ledge-rs
uv sync --project crates/ledge-rs-py --extra fsspec      # builds the extension into crates/ledge-rs-py/.venv
uv run --project crates/ledge-rs-py --no-sync python     # a Python with ledgers importable
```

## DataFrames in, DataFrames out

`write_table` takes a DataFrame and `read_table` gives one back. The file format comes from the path's extension.

```python
import polars as pl
import ledgers

repo = ledgers.Repository.in_memory()
repo.create_branch("run-7")

orders = pl.DataFrame({"order": [7, 8], "customer": [3, 1], "total": [19.5, 4.25]})
repo.write_table("run-7", "orders/2026-12-24.parquet", orders)
repo.commit("run-7", "run 7: orders")

# Read it back at any ref: a branch, a tag, a commit id, or main~3.
back = pl.DataFrame(repo.read_table("run-7", "orders/2026-12-24.parquet", columns=["order", "total"]))
print(back.shape)                        # (2, 2)

# The same data gives the same bytes, so writing it again changes nothing.
repo.write_table("run-7", "orders/2026-12-24.parquet", orders)
print(repo.uncommitted("run-7"))         # []
```

- **Inputs:** anything that exports an Arrow stream (`__arrow_c_stream__`):
  - Polars, PyArrow and DuckDB tables;
  - pandas 2.2+, or older pandas with pyarrow installed. The index is dropped; pass `index=True` to keep it as columns;
  - a `TableReader`, so a table can be copied without a round trip through Python.

  `put` and `commit_files` take tables too, alongside `bytes`.
- **Outputs:** `read_table` returns a `TableReader`. Pass it to `pl.DataFrame(...)`, `pyarrow.table(...)` (then `.to_pandas()` for pandas) or `duckdb.from_arrow(...)`.
  - It reads the commit the ref resolves to, so uncommitted changes aren't included.
  - It can be consumed once.
  - With `columns=`, a Parquet read fetches only those columns' bytes.
- **Formats:**
  - `.parquet`, which is also the default for any other extension. Snappy-compressed unless you pass `compression=`; `row_group_size=` is optional;
  - `.csv` and `.tsv`;
  - `.json`, `.jsonl` and `.ndjson`, all written as JSON lines.
- **Casts:** when a format can't store a column's type, the column is cast, with a `ledgers.TypeCoercionWarning`. For example, a list column in a CSV becomes JSON text. `strict=True` raises instead. Unions can't be cast, so they raise.
- **Memory:** tables stream in both directions, one batch at a time, with the GIL released. A 2 GB table writes and reads in well under 100 MB.
- **Scope:** single files only. Delta Lake and Iceberg tables are delta-rs's job, through [`deltalake-ledge`](https://github.com/guarapiche-labs/ledge-rs/issues/271), and the catalogs' ([#272](https://github.com/guarapiche-labs/ledge-rs/issues/272), [#273](https://github.com/guarapiche-labs/ledge-rs/issues/273)).

## Lazy Parquet scans (Polars and DuckDB)

`scan_parquet` and `scan_duckdb` resolve a ref once for snapshot isolation, ask for direct-read URLs via `locations`, and hand those URLs straight to Polars' Rust reader or DuckDB's C++ reader with full projection pushdown, predicate pushdown, and range-based row-group pruning:

```python
import tempfile
import polars as pl
import ledgers

with tempfile.TemporaryDirectory() as d:
    repo = ledgers.Repository.local(d, create=True)  # or .s3(...), .azure(...), .connect(...)
    repo.set_protected_branches([])
    repo.write_table("main", "orders/part-0.parquet", pl.DataFrame({"order": [1, 2], "total": [5.0, 20.0]}))
    repo.commit("main", "seed orders")

    lf = repo.scan_parquet("main", "orders/")
    summary = lf.filter(pl.col("total") > 10).select("order", "total").collect()
    assert summary.to_dicts() == [{"order": 2, "total": 20.0}]
```

When direct reads are unavailable (`in_memory`, a server without direct reads, or `direct="never"`), `scan_parquet` falls back to a Polars IO plugin backed by `ledge-rs-tables` (pushing column projection and row limits into Rust), and `scan_duckdb` falls back to `from_arrow(...)`. Pass `plain=True` to opt in to plain bucket URIs (`s3://…` / `az://…`) when enabled on the server.

`locations(reference, paths, *, plain=False)` exposes the underlying commit-consistent URL batch directly (chunked at 1,000 paths on remote servers). Signed URLs are redacted from `repr()` and `str()`.

## From a pipeline run to a merged branch

A repository lives in a directory or bucket prefix. This one is in memory, so the example runs anywhere; `Repository.local("/data/lake", create=True)` or `Repository.s3("bucket", "lake", create=True)` work the same way.

```python
import ledgers

repo = ledgers.Repository.in_memory()
repo.set_protected_branches([])          # main is protected by default: merges only

# Seed main with one file and commit.
repo.put("main", "customers.csv", b"id,name\n1,Ada\n2,Grace\n", content_type="text/csv")
first = repo.commit("main", "load customers", {"source": "crm"})

# A pipeline run works on its own branch; nothing it writes is visible on main yet.
repo.create_branch("run-42", "main")
repo.put("run-42", "customers.csv", b"id,name\n1,Ada\n2,Grace\n3,Edsger\n")
repo.put("run-42", "orders/2026-12-20.csv", b"order,customer\n7,3\n")
print(repo.uncommitted("run-42"))        # [('customers.csv', 'changed'), ('orders/2026-12-20.csv', 'added')]
repo.commit("run-42", "run 42: new customer and orders", author="airflow@example.com")

# Review: which files changed, and which rows.
print(repo.diff("main", "run-42"))       # [('customers.csv', 'changed'), ('orders/2026-12-20.csv', 'added')]
rows = repo.diff_rows("main", "run-42", "customers.csv")
print(rows.added.to_pylist())            # [{'id': 3, 'name': 'Edsger'}]

# Publish: merge the run into main (atomic; fails if main has uncommitted changes).
merged = repo.merge("run-42", "main")
assert repo.get("main", "orders/2026-12-20.csv") == b"order,customer\n7,3\n"
print([c["message"] for c in repo.log("main", limit=3)])

# Every version stays addressable: by commit id, tag, or expression.
repo.create_tag("v1", merged)
assert repo.get(first, "customers.csv") == b"id,name\n1,Ada\n2,Grace\n"
assert repo.get("main~1", "customers.csv") == repo.get(first, "customers.csv")
repo.delete_branch("run-42")
```

## Many repositories: `Catalog`

```python
import ledgers

catalog = ledgers.Catalog.in_memory()    # or .local(dir), .s3(bucket, prefix), .azure(...), .connect(url)
sales = catalog.create_repo("sales")
print(catalog.repos(), "sales" in catalog)
```

## Through `ledge-server`

The same `Repository` API works against a server, with the server's authentication and roles applied:

```python
import ledgers

repo = ledgers.Repository.connect(
    "https://ledge.example.com", "sales",
    access_key_id="LK...", secret="...",  # or token=..., or token_file= (e.g. a Kubernetes projected token)
)
```

## Batch commits, history, files

- `commit_files(branch, {"path": bytes_or_dataframe, "gone.csv": None}, message)` writes and commits in one step, without staging: the fast path for a run that knows its whole output.
- `log(ref, path="customers.csv")` lists the commits that changed one file; `stat`, `list(ref, prefix, recursive=False, detail=True)`, `copy`, `move` and `delete(..., recursive=True)` work on files and directories without copying bytes.
- `get(ref, path, start, end)` reads a byte range; `reset`, `reset_hard` and `revert` undo work like their git namesakes.
- `fsck()` checks integrity; `verify_signatures()` checks signed commits; `gc(dry_run=False)` removes unreferenced data.

## pandas, Polars, PyArrow, DuckDB: `ledge://`

With the `fsspec` extra, any fsspec-aware tool reads and writes `ledge://<repo>/<ref>/<path>`:

```python
import polars as pl
df = pl.read_csv("ledge://sales/main/customers.csv", storage_options={"location": "/data/lake"})
```

Reads of committed Parquet fetch only the byte ranges they need. See [design 0010](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/design/0010-fsspec.md).

## Several writers at once

Give each pipeline run its own branch and merge it: a merge detects when both sides changed the same path. `commit_files` on a shared branch is last-writer-wins per path, and retrying a write after a timeout can apply it twice. [Consistency guarantees and limits](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/consistency.md) lists what holds and what doesn't yet.

## Errors

All errors derive from `ledgers.LedgeError`. Four of them are also the matching standard exception, so `except FileNotFoundError:` works too: `NotFoundError` (`FileNotFoundError`), `AlreadyExistsError` (`FileExistsError`), `InvalidArgumentError` (`ValueError`) and `PermissionDeniedError` (`PermissionError`). The ones to handle in pipelines:

| Exception | When |
| --- | --- |
| `NotFoundError` | No such repository, branch, tag or commit |
| `ConflictError` | A merge touches the same paths on both sides; `e.args[1]` lists them. Retry with `strategy="source-wins"` or `"dest-wins"`, or fix the branch |
| `DirtyBranchError` | Merging into a branch with uncommitted changes |
| `BranchProtectedError` | Writing to a protected branch (by default `main`; merge into it instead) |
| `NoChangesError`, `NothingToMergeError` | Nothing to commit, nothing to merge |
| `ConcurrentUpdateError` | The branch kept moving under heavy contention; retry |
| `LedgeError` with `rate-limited` (429) | The server's rate limit (design 0014). The client already waited and retried three times; slow down, or ask the operator about the limits |
| `AuthenticationError`, `PermissionDeniedError` | Server only: bad credentials, or a missing role |

## More

- The demo notebook, [`examples/python/demo.py`](https://github.com/guarapiche-labs/ledge-rs/blob/main/examples/python/demo.py) (marimo): bronze/silver/gold, a branch per run, row-level diff, approve and merge. Run it with [docs/quickstart.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/quickstart.md).
- Type stubs ship with the package (`ledgers/_ledgers.pyi`), so editors show every method and option.
