"""ledge:// paths with pandas and Polars (fsspec).

    uv sync --project crates/ledge-rs-py --extra demo --extra fsspec --group interop
    uv run --project crates/ledge-rs-py python examples/python/fsspec_example.py

A pipeline step reads its input from `main`, writes its output to a run
branch through ordinary file APIs, commits, and merges. Point `location` at a
ledge-server URL instead to do the same over HTTP.
"""

import tempfile

import fsspec
import pandas as pd
import polars as pl

import ledgers

lake = tempfile.mkdtemp(prefix="ledge-fsspec-")
catalog = ledgers.Catalog.local(lake)
silver = catalog.create_repo("silver")
silver.create_branch("load")
silver.commit_files(
    "load",
    {"customers.csv": b"id,name,country\n1,Ada,UK\n2,Grace,US\n"},
    "initial load",
    expected_head=silver.resolve("load"),
)
silver.merge("load", "main")

opts = {"location": lake}  # storage_options for every call below

# pandas understands ledge:// URLs directly.
customers = pd.read_csv("ledge://silver/main/customers.csv", storage_options=opts)
print(customers)

# A run branch: write through fsspec, then commit once (writes are staged until then).
silver.create_branch("run-1")
by_country = customers.groupby("country").size().reset_index(name="customers")
by_country.to_parquet("ledge://silver/run-1/marts/by_country.parquet", storage_options=opts)

fs = fsspec.filesystem("ledge", **opts)
print(fs.ls("ledge://silver/run-1/marts", detail=False))
fs.commit("ledge://silver/run-1", "run 1: customers by country")

# Polars reads through an fsspec file object, at any ref (here: the run branch).
with fsspec.open("ledge://silver/run-1/marts/by_country.parquet", **opts) as f:
    print(pl.read_parquet(f))

silver.merge("run-1", "main")
print([c["message"] for c in silver.log("main", 3)])
