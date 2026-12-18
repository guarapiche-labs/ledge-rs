# Python examples

## `demo.py`: branch, change, review, merge

A [marimo](https://marimo.io) notebook that walks through the everyday loop:

1. a catalog with three repositories, `bronze`, `silver` and `gold`;
2. an initial load into `main` (protected, so it goes through a branch);
3. a feature branch with a new file, plus rows added to and deleted from an existing file;
4. the review: file-level and row-level diffs (Polars);
5. an **Approve & merge** button that merges the branch into `main`.

```sh
pip install ledge-rs marimo polars     # or, from a checkout: maturin develop in crates/ledge-rs-py
marimo edit examples/python/demo.py    # interactive
python examples/python/demo.py         # as a script (approves the merge itself)
```

The lake is written to `./demo-lake` (override with `LEDGE_DEMO_DIR`). It uses the
same layout as `ledge-server`, so you can serve it afterwards:

```sh
ledge --repo ./demo-lake ui              # web UI at http://127.0.0.1:8080/ui
ledge-server --storage ./demo-lake --auth none   # or the full service (API + UI)
```

In the UI, open **silver → Compare** to see the same row-level diff, or **SQL** to
query `customers` and `regions` at any branch or commit.
