---
title: ledge-rs
---

![ledge-rs](assets/brand/imagotype.svg){ width="560" }

**Git-style version control for data lakes, written in Rust.** Branch, commit, diff and merge over object storage: a pipeline run writes to a branch, and a merge publishes the result to the lake only if the run succeeded.

ledge-rs is a from-scratch, clean-room reinterpretation of the ideas behind [lakeFS](https://docs.lakefs.io/). It started after lakeFS moved to the Business Source License in 1.87.0. It is not a fork and contains no lakeFS code. It is dual-licensed MIT or Apache-2.0, and will never be relicensed under a source-available license.

ledge-rs is an independent project. It is not affiliated with, endorsed by or sponsored by Treeverse. lakeFS is a trademark of its owner, used here only to describe compatibility.

!!! note "Status: beta (v0.1)"
    The core, the server, the Python and Rust clients, the CLI, the web UI and the Helm chart are ready for evaluation and pilots. The storage format is frozen from v0.1.0 ([ADR 0010](adr/0010-storage-format-v1.md)): later versions read the repositories it writes. APIs may still change before 1.0.

## What it does

- **Branches, commits, tags, merges and diffs** over S3, S3-compatible stores, Azure Blob / ADLS Gen2 or a local disk. Every bit of metadata lives in the bucket next to the data, written with conditional writes: there is no database to run ([ADR 0004](adr/0004-metadata-in-object-storage.md)).
- **Row-level diffs** of CSV, Parquet and JSON-lines tables, and read-only **SQL** over them at any ref, in the web UI.
- **A stateless server** (`ledge-server`) for Kubernetes: OIDC and service principals, role-based access, a tamper-evident audit log, signed commits, request limits, Prometheus metrics, and a Helm chart.
- **Clients:** Python (`ledgers`, with an `fsspec` filesystem for pandas, Polars, PyArrow and DuckDB), Rust, and the `ledge` CLI. Each one works directly on a bucket or through a server, with the same methods.

## A pipeline run in five lines

=== "Python"

    ```python
    import ledgers

    repo = ledgers.Repository.in_memory()        # or .local(path), .s3(bucket, prefix), .connect(url, "sales")
    repo.create_branch("run-42")
    repo.commit_files("run-42", {"out/part-0.parquet": b"..."}, "run 42 outputs",
                      expected_head=repo.resolve("run-42"))  # fails if someone changed these paths first
    repo.merge("run-42", "main")                 # one commit on main; ConflictError if paths clash
    repo.get("main", "out/part-0.parquet")
    ```

=== "CLI"

    ```sh
    export LEDGE_REPO=./lake                     # or s3://bucket/prefix, az://container/prefix
    ledge init
    ledge branch run-42
    ledge put run-42 part-0.parquet out/part-0.parquet
    ledge commit run-42 -m "run 42 outputs"
    ledge merge run-42 main                      # exit code 3 on conflict
    ```

## Where to go next

| You want to… | Read |
| --- | --- |
| Try it on your machine in 15 minutes | [Quick start](quickstart.md) |
| Use it from Python | [Python quick start](python/quickstart.md), then the [Python API](python/api.md) |
| Use it from Rust | [Rust crates](rust.md) |
| Run it on Kubernetes | [Deploying](deploying.md), [Securing the storage](securing-storage.md), [Backup and restore](backup-restore.md) |
| Check a release you downloaded | [Verifying releases](verifying-releases.md) |
| Understand an error | [Errors](errors.md) |
| Know why it is built this way | [Design notes](design/README.md) and [Architecture decisions](adr/README.md) |

## The clean-room wall

ledge-rs is built only from **public prose documentation**. No one working on it, human or AI, reads lakeFS source code or runs a lakeFS release, of any version, and tooling enforces that. Every design note lists the public sources it came from. See [CLEAN_ROOM.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/CLEAN_ROOM.md) and [ADR 0002](adr/0002-clean-room-wall.md).

*The lakeFS name and logo belong to Treeverse. ledge-rs is an independent project, not affiliated with or endorsed by Treeverse. "lakeFS-compatible" describes behavior only.*
