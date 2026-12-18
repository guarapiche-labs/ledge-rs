# /// script
# requires-python = ">=3.10"
# dependencies = ["ledge-rs", "marimo>=0.26", "polars>=1"]
# ///
"""ledgers in five minutes: branch, change, review, merge.

Interactive:  marimo edit examples/python/demo.py
As a script:  python examples/python/demo.py   (approves the merge itself)
"""

import marimo

__generated_with = "0.26.1"
app = marimo.App(width="medium", app_title="ledgers demo")


@app.cell(hide_code=True)
def _(mo):
    mo.md(r"""
    # ledgers: Git for your data lake

    This notebook walks through the everyday loop:

    1. create repositories, one per layer (**bronze**, **silver**, **gold**);
    2. load data into `main`;
    3. branch, then make two changes: **a new file**, and **rows added and deleted** in an existing file;
    4. review the diff, file by file and row by row;
    5. **approve** and merge into `main`.

    Everything runs in-process against a local directory. The same code works
    against S3 (`Catalog.s3`) or a ledge-server (`Catalog.connect`).
    """)
    return


@app.cell
def _():
    import io
    import os
    import shutil
    from pathlib import Path

    import marimo as mo
    import polars as pl

    import ledgers

    return Path, io, ledgers, mo, os, pl, shutil


@app.cell
def _(Path, ledgers, os, shutil):
    # A fresh lake on every run. Point LEDGE_DEMO_DIR elsewhere to keep it.
    lake = Path(os.environ.get("LEDGE_DEMO_DIR", "demo-lake")).resolve()
    shutil.rmtree(lake, ignore_errors=True)

    catalog = ledgers.Catalog.local(lake, committer="gian@example.com")
    for layer in ("bronze", "silver", "gold"):
        catalog.create_repo(layer)
    silver = catalog.repo("silver")
    return catalog, lake, silver


@app.cell(hide_code=True)
def _(catalog, lake, mo):
    mo.md(
        f"""
        ## 1. One catalog, many repositories

        The catalog in `{lake}` holds **{", ".join(catalog.repos())}**. Each one has its own
        branches and history. Below, we work in **silver**.
        """
    )
    return


@app.cell
def _(io, pl):
    def csv_bytes(df: pl.DataFrame) -> bytes:
        buf = io.BytesIO()
        df.write_csv(buf)
        return buf.getvalue()

    def read_csv(data: bytes | None) -> pl.DataFrame:
        return pl.read_csv(io.BytesIO(data)) if data else pl.DataFrame()

    customers = pl.DataFrame(
        {
            "id": [1, 2, 3, 4, 5],
            "name": ["Ada", "Grace", "Linus", "Margaret", "Ken"],
            "country": ["UK", "US", "FI", "US", "US"],
        }
    )
    return csv_bytes, customers, read_csv


@app.cell
def _(csv_bytes, customers, silver):
    # `main` is protected: it only accepts merges. The initial load goes
    # through a branch too, as one atomic commit.
    silver.create_branch("initial-load")
    silver.commit_files(
        "initial-load",
        {"customers.csv": csv_bytes(customers)},
        "Load customers",
        {"source": "crm-export"},
    )
    silver.merge("initial-load", "main", message="Initial load")
    silver.delete_branch("initial-load")
    loaded = silver.log("main")[0]
    return (loaded,)


@app.cell(hide_code=True)
def _(customers, loaded, mo):
    mo.vstack(
        [
            mo.md(
                f"## 2. Data in `main`\n\nCommit `{loaded['id'][:12]}`: *{loaded['message']}*"
            ),
            mo.ui.table(customers, selection=None),
        ]
    )
    return


@app.cell
def _(csv_bytes, customers, pl, silver):
    # 3. A feature branch with two changes.
    branch = "enrich-customers"
    silver.create_branch(branch, "main")

    # (a) a new file
    regions = pl.DataFrame(
        {"country": ["UK", "US", "FI", "DE"], "region": ["EMEA", "AMER", "EMEA", "EMEA"]}
    )
    silver.put(branch, "regions.csv", csv_bytes(regions), content_type="text/csv")

    # (b) delete two rows and add three in an existing file
    updated = pl.concat(
        [
            customers.filter(~pl.col("id").is_in([2, 5])),
            pl.DataFrame(
                {
                    "id": [6, 7, 8],
                    "name": ["Barbara", "Frances", "Edsger"],
                    "country": ["US", "US", "DE"],
                }
            ),
        ]
    )
    silver.put(branch, "customers.csv", csv_bytes(updated), content_type="text/csv")
    staged = silver.uncommitted(branch)
    head = silver.commit(branch, "Add regions; refresh customers", author="analyst@example.com")
    return branch, head, staged


@app.cell(hide_code=True)
def _(branch, head, mo, staged):
    mo.md(
        f"""
        ## 3. Changes on `{branch}`

        Staged before the commit: {", ".join(f"`{p}` ({k})" for p, k in staged)}.
        Committed as `{head[:12]}`. `main` has not changed.
        """
    )
    return


@app.cell
def _(branch, pl, read_csv, silver):
    # 4. Review: which files changed, then which rows.
    files = silver.diff("main", branch)

    def row_diff(path: str) -> pl.DataFrame:
        before = read_csv(silver.get("main", path))
        after = read_csv(silver.get(branch, path))
        if before.is_empty():
            return after.with_columns(pl.lit("+").alias("±"))
        if after.is_empty():
            return before.with_columns(pl.lit("-").alias("±"))
        return pl.concat(
            [
                before.join(after, on=before.columns, how="anti").with_columns(pl.lit("-").alias("±")),
                after.join(before, on=after.columns, how="anti").with_columns(pl.lit("+").alias("±")),
            ]
        ).select("±", *before.columns)

    rows = {path: row_diff(path) for path, _ in files}
    return files, rows


@app.cell(hide_code=True)
def _(branch, files, mo, rows):
    mo.vstack(
        [
            mo.md(f"## 4. Review `main...{branch}`"),
            mo.ui.table(
                [{"path": p, "change": k, "rows": len(rows[p])} for p, k in files],
                selection=None,
                label="Files",
            ),
            mo.ui.tabs({p: mo.ui.table(rows[p], selection=None) for p, _ in files}),
        ]
    )
    return


@app.cell(hide_code=True)
def _(mo):
    approve = mo.ui.run_button(label="Approve & merge into main", kind="success")
    approve
    return (approve,)


@app.cell
def _(approve, branch, mo, silver):
    # 5. Approve and merge. Outside a notebook (as a script), approve directly.
    mo.stop(
        mo.running_in_notebook() and not approve.value,
        mo.md("*Review the diff, then approve to merge.*"),
    )
    merged = silver.merge(
        branch,
        "main",
        message=f"Merge {branch}",
        author="reviewer@example.com",
    )
    silver.delete_branch(branch)
    history = silver.log("main")
    return (history,)


@app.cell(hide_code=True)
def _(history, lake, mo, read_csv, silver):
    mo.vstack(
        [
            mo.md("## 5. Merged: `main` history"),
            mo.ui.table(
                [
                    {
                        "commit": c["id"][:12],
                        "message": c["message"],
                        "author": c["author"] or c["committer"],
                        "committer": c["committer"],
                    }
                    for c in history
                ],
                selection=None,
            ),
            mo.ui.table(read_csv(silver.get("main", "customers.csv")), selection=None, label="customers.csv on main"),
            mo.md(
                f"""
                Browse the lake: `ledge-server --storage {lake} --auth none`, then open
                <http://localhost:8080/ui>. Time travel: `silver.get("main~1", "customers.csv")`.
                """
            ),
        ]
    )
    return


if __name__ == "__main__":
    app.run()
