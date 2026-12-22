# Python examples

## `demo.py`: branch, change, review, merge

A [marimo](https://marimo.io) notebook that walks through the everyday loop:

1. a catalog with three repositories, `bronze`, `silver` and `gold`;
2. an initial load into `main` (protected, so it goes through a branch);
3. a feature branch with a new file, plus rows added to and deleted from an existing file;
4. the review: file-level and row-level diffs (Polars);
5. an **Approve & merge** button that merges the branch into `main`.

Step by step (build, run, then open the web UI on the result): **[docs/quickstart.md](../../docs/quickstart.md)**. In short, from a checkout:

```sh
uv sync --project crates/ledge-rs-py --extra demo                          # ledgers + marimo + Polars, locked
uv run --project crates/ledge-rs-py marimo edit examples/python/demo.py    # interactive
uv run --project crates/ledge-rs-py python examples/python/demo.py         # as a script (approves the merge itself)
```

The demo's dependencies are the `demo` extra of the package: `pip install "ledge-rs-py[demo]"` once it is published (#25). Python 3.11+ (marimo).

The lake is written to `./demo-lake` (override with `LEDGE_DEMO_DIR`). It uses the
same layout as `ledge-server`, so you can serve it afterwards:

```sh
ledge --repo ./demo-lake ui              # web UI at http://127.0.0.1:8080/ui
ledge-server --storage ./demo-lake --auth none   # or the full service (API + UI)
```

In the UI, open **silver → Compare** to see the same row-level diff, or **SQL** to
query `customers` and `regions` at any branch or commit.

## `fsspec_example.py`: `ledge://` paths in pandas and Polars

A pipeline step that reads `ledge://silver/main/customers.csv` with pandas, writes a Parquet file to a run branch with `to_parquet("ledge://silver/run-1/...")`, commits, reads it back with Polars at the run branch, and merges. The filesystem is `ledgers.fs.LedgeFileSystem` ([design 0010](../../docs/design/0010-fsspec.md)).

```sh
uv sync --project crates/ledge-rs-py --extra demo --extra fsspec --group interop   # + fsspec, pandas, pyarrow
uv run --project crates/ledge-rs-py python examples/python/fsspec_example.py
```
