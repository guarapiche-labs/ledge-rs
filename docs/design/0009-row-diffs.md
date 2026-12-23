# Row-level diffs of tables, everywhere

- **Status:** Implemented
- **Date:** 2026-12-19
- **Crates:** `ledge-rs-tables` (new), `ledge-rs-ui`, `ledge-rs-cli`, `ledge-rs-py`

## Problem

Pipelines rewrite tables run after run. Reviewing a run means asking which rows changed, not just which files. Until now only the web UI could answer that (design 0003), with DataFusion. The CLI and Python listed changed paths, and the demo notebook rebuilt the row diff itself with Polars anti-joins (#101).

## Design

### One implementation, no SQL engine

A new crate, **`ledge-rs-tables`**, reads CSV, TSV, Parquet and JSON lines into Apache Arrow and computes the row diff on Arrow data. The UI, the CLI and Python all call it.

The diff is a **multiset difference**. A row that appears twice in the old version and once in the new one is one removed row (git's line diff counts duplicates the same way):
1. Convert every row of both versions to Arrow's **row format** (`arrow::row`), a byte encoding that compares equal exactly when all columns are equal (nulls equal nulls).
2. Count the new version's rows by their encoding. Walk the old version in file order: a row with a remaining count uses one up, any other row is **removed**. Then do the same the other way round for **added** rows.
3. Take those rows out of the original batches (`take`), so the result keeps the column types.

The cost is linear in rows. Memory is about the two tables plus their row encodings. Each version is capped at **256 MiB** of file size (`MAX_INPUT`) for the CLI and Python, which use the caller's own memory. The UI, on the shared server, allows 32 MiB for both versions together (#282).

The UI previously did this with SQL: numbered duplicates, then `EXCEPT`, in DataFusion. The new version produces the same multiset without an engine. DataFusion stays in the UI for the SQL page only.

### What is compared

- **Same columns required.** Both versions must have the same column names in the same order. Otherwise the result is `SchemaChanged` (old and new columns), and the UI falls back to a text diff, as before. Schema diffs are #48.
- **Type drift.** CSV and JSON schemas are inferred, so a column can be `Int64` in one version and `Float64` in the next (`20` becomes `20.5`). In that case both versions are **re-read with that column as text**, so values compare as they were written. Parquet types come from the file; differing Parquet column types are cast to text.
- **Order is ignored; output keeps file order.** Reordered rows are no change. Removed rows come in the old file's order and added rows in the new file's. (The UI used to sort them by every column.)
- **Missing side.** An added file is all added rows; a deleted file is all removed rows.
- **Committed only.** `diff_rows(left, right, path)` resolves both refs to commits first, like `diff`. Uncommitted changes are not included.

### Surfaces

- **Rust:** `ledge_rs_tables::{diff_rows (via any Repo), diff_bytes, row_diff, read, read_as, display_rows, json_rows}`. The crate re-exports `arrow`.
- **CLI:** `ledge diff <left> <right> [PATH...] [--rows]`. Paths filter the changes (a file, or a directory and everything under it), with or without `--rows`. Text output keeps one name-status line per file, `M\tpath\t-R +A rows`, followed by tab-separated rows marked `-` or `+` under a `±` header. With `--json`, each file carries its `columns`, `removed` and `added` rows as JSON objects (nulls kept), or an `error`. Files that aren't tables are listed without rows.
- **Python:** `repo.diff_rows(left, right, path) -> RowDiff`, with `.columns`, `.removed` and `.added`. Each side is a `Rows` object, which implements the **Arrow PyCapsule interface** (`__arrow_c_stream__`). `polars.DataFrame(d.added)`, `pyarrow.table(d.added)` and DuckDB read it with its Arrow types and without a copy through Python. `to_pylist()` returns dicts of native Python values (dates and timestamps as `datetime` objects, `bytes`, `decimal.Decimal`, nested lists and dicts), and iterating a `Rows` yields the same dicts. Errors: `InvalidArgumentError` (not a table, changed columns, unreadable, too large) and `NotFoundError`.
- **Demo:** the review cell uses `diff_rows` instead of its own anti-joins (#101's definition of done).
- **UI:** the compare and commit pages use the crate. Row diffs now also work when the UI is built without the `sql` feature.

### Build size

Arrow and Parquet (with the usual Parquet codecs) are new in the Python extension. Measured on the release profile, stripped and gzipped: **4.8 MB → 9.9 MB**. Dropping the brotli and lz4 codecs saves only about 0.6 MB, so they stay. The feature is behind the `ledge-rs-py` cargo feature **`tables`**, which is on by default. A lean wheel without `diff_rows` is a one-line change if the size ever matters more than the feature. The CLI and server already contain Arrow (DataFusion), so their size doesn't change. `ledge-rs-tables` pins `arrow`/`parquet` to the versions DataFusion uses, so the workspace builds one Arrow.

## Alternatives considered

- **Move the DataFusion version into a shared crate** (the issue's first idea): it would put DataFusion (tens of MB, long builds) into the Python wheel, or keep Python without row diffs.
- **Sort-merge instead of hashing:** same result, needs a sort of both sides; hashing the row encoding is simpler and linear.
- **Key-based diffs** ("row 42 changed column `name`"): needs a primary key that CSV files don't declare. A possible follow-up, with a user-supplied key.
- **Python: a pyarrow dependency, or IPC bytes:** the PyCapsule interface needs neither and works with Polars, pyarrow and DuckDB.

## Sources

No external sources: Arrow's row format and the PyCapsule interface are used as documented by the Apache Arrow project; the rest is ledge's own design (0003, 0006).

- [x] I did not consult lakeFS source code (any version) for this design.
