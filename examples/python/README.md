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
uv venv .venv && uv pip install -p .venv maturin marimo polars
(cd crates/ledge-rs-py && VIRTUAL_ENV=../../.venv ../../.venv/bin/maturin develop --release)
.venv/bin/marimo edit examples/python/demo.py    # interactive
.venv/bin/python examples/python/demo.py         # as a script (approves the merge itself)
```

(`pip install ledge-rs` works once the package is published, #25.)

The lake is written to `./demo-lake` (override with `LEDGE_DEMO_DIR`). It uses the
same layout as `ledge-server`, so you can serve it afterwards:

```sh
ledge --repo ./demo-lake ui              # web UI at http://127.0.0.1:8080/ui
ledge-server --storage ./demo-lake --auth none   # or the full service (API + UI)
```

In the UI, open **silver → Compare** to see the same row-level diff, or **SQL** to
query `customers` and `regions` at any branch or commit.
