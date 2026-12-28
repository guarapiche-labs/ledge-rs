<h1 align="center"><img src="docs/assets/brand/imagotype.svg" alt="ledge-rs" width="560"></h1>

**Git-style version control for data lakes, written in Rust.** Branch, commit, diff and merge over object storage: a pipeline run writes to a branch, and a merge publishes the result to the lake only if the run succeeded.

ledge-rs is a from-scratch, clean-room reinterpretation of the ideas behind [lakeFS](https://docs.lakefs.io/), started after lakeFS moved to the Business Source License in 1.87.0. It is not a fork, and it contains no lakeFS code.

ledge-rs is an independent project. It is not affiliated with, endorsed by or sponsored by Treeverse. lakeFS is a trademark of its owner, used here only to describe compatibility.

**Documentation:** <https://guarapiche-labs.github.io/ledge-rs/> · Python API: [ledgers](https://guarapiche-labs.github.io/ledge-rs/latest/python/api/) · Rust: [docs.rs](https://docs.rs/ledge-rs-core)

> **Status: beta (v0.1).** The core, the server, the Python and Rust clients, the CLI, the web UI and the Helm chart are ready for evaluation and pilots. The storage format is frozen from v0.1.0 ([ADR 0010](docs/adr/0010-storage-format-v1.md)): later versions read the repositories it writes. APIs may still change before 1.0, and the [changelog](CHANGELOG.md) calls out breaking changes. See [the roadmap](#roadmap).

## Licensing pledge

ledge-rs is dual-licensed under either of

- [MIT license](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.

> **ledge-rs will never be relicensed under a source-available or non-open-source license.**
> Contributions are accepted under the [DCO](CONTRIBUTING.md#developer-certificate-of-origin), with no CLA, so no single party holds the rights needed to relicense it.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in this project, as defined in the Apache-2.0 license, is dual-licensed as above, without any additional terms or conditions.

## The clean-room wall

ledge-rs is built only from **public prose documentation**. No one working on it, human or AI, reads lakeFS source code or runs a lakeFS release, of any version.

Because most of this code is written with AI agents, the wall is **enforced by tooling**, not just stated as policy. One rule engine, [`tools/clean-room/wall.py`](tools/clean-room/wall.py), blocks any attempt to reach lakeFS source. It runs in five places:

| Where | Adapter | What it does |
| --- | --- | --- |
| pi agent | [`.pi/extensions/clean-room-wall.ts`](.pi/extensions/clean-room-wall.ts) | Blocks tool calls, redacts tool output, refuses pasted source |
| Claude Code | [`.claude/settings.json`](.claude/settings.json) | Same, via `PreToolUse`, `PostToolUse` and `UserPromptSubmit` hooks |
| Antigravity | [`.agents/hooks.json`](.agents/hooks.json) | Same, via `PreToolUse`, `PostToolUse` and `PreInvocation` hooks |
| git | [`.githooks/`](.githooks) | Scans staged files and checks DCO sign-off |
| CI | [`.github/workflows/ci.yml`](.github/workflows/ci.yml) | Scans the whole tree on every push and pull request |

The full policy, including what is allowed, what is forbidden and what to do if something slips through, is in **[CLEAN_ROOM.md](CLEAN_ROOM.md)**.

## Layout

| Path | What |
| --- | --- |
| `crates/ledge-rs-core` | The core library: refs, commits, staging, diff, merge |
| `crates/ledge-rs-cli` | The `ledge` command-line tool. `--no-default-features` builds a lean `ledge` without the web UI and row diffs (no DataFusion, Arrow or axum); the features are `ui`, `sql` and `tables` |
| `crates/ledge-rs-server` | The `ledge-server` HTTP service |
| `crates/ledge-rs-client` | HTTP client; implements the same `Repo` interface as the core |
| `crates/ledge-rs-tables` | Tabular files (CSV, TSV, Parquet, JSON lines) as Arrow, and row-level diffs |
| `crates/ledge-rs-py` | Python bindings (PyO3 + maturin), published to PyPI as `ledge-rs-py`, imported as `ledgers` |
| `docs/scope.md` | Project scope and milestone plan |
| `docs/adr/` | Architecture decision records |
| `docs/design/` | Design notes, each citing the public sources it was built from |
| `tools/clean-room/` | The clean-room wall engine and its tests |

## Quick look

**Try it:** [docs/quickstart.md](docs/quickstart.md) builds everything, runs the demo notebook (bronze/silver/gold, branch, row-level diff, approve & merge) and opens the web UI on the result.

**Use it from code:** the [Python quick start](crates/ledge-rs-py/README.md) (`ledgers`: from install to a merged branch, `Catalog`, `ledge://` for pandas/Polars, errors) and the [Rust client](crates/ledge-rs-client/README.md) (`Client`, `RemoteRepository`, the `Repo` trait). Before several writers share one branch, read [Consistency guarantees and limits](docs/consistency.md).

```python
import ledgers

repo = ledgers.Repository.in_memory()        # or .local(path) / .s3(bucket, prefix) / .connect(url, "sales")
repo.create_branch("run-42")
repo.commit_files("run-42", {"out/part-0.parquet": b"..."}, "run 42 outputs",
                  expected_head=repo.resolve("run-42"))  # fails if someone changed these paths first
repo.merge("run-42", "main")                 # one commit on main; ConflictError if paths clash
repo.get("main", "out/part-0.parquet")
```

```sh
export LEDGE_REPO=./lake                     # or s3://bucket/prefix, az://container/prefix, or https://ledge.example.com/<repo>
ledge init
ledge branch run-42
ledge put run-42 part-0.parquet out/part-0.parquet
ledge commit run-42 -m "run 42 outputs"
ledge merge run-42 main                      # exit code 3 on conflict, 4 if main has uncommitted changes
ledge log --oneline
ledge log main -- out/part-0.parquet         # only the commits that changed a path (or a directory)
ledge ls main out                            # one directory; -R for every path below it
ledge cp -r run-42 out archive/42            # copies, moves (mv) and rm -r never copy bytes
```

Run the service (design in [docs/design/0002](docs/design/0002-service.md)):

```sh
# Development: no authentication (loud warning). Production: --auth on (below).
ledge-server --storage ./lake --auth none          # or s3://… / az://…; metrics on :9090
curl -XPOST localhost:8080/api/v1/repos -H 'content-type: application/json' -d '{"name":"sales"}'
curl -XPOST localhost:8080/api/v1/repos/sales/branches -H 'content-type: application/json' -d '{"name":"run-1"}'
curl -XPUT  localhost:8080/api/v1/repos/sales/branches/run-1/objects/out/a.csv --data-binary @a.csv
curl -XPOST localhost:8080/api/v1/repos/sales/branches/run-1/commits -H 'content-type: application/json' -d '{"message":"run 1"}'
curl -XPOST localhost:8080/api/v1/repos/sales/branches/main/merge   -H 'content-type: application/json' -d '{"source":"run-1"}'
```

On Kubernetes, use the Helm chart (`deploy/helm/ledge`, image `ghcr.io/guarapiche-labs/ledge-rs`); see [docs/deploying.md](docs/deploying.md).

With `--auth on`, callers authenticate with OIDC bearer tokens (`--oidc-issuer`, `--oidc-audience`, `--admins`) and/or access keys of service principals (HTTP Basic). The first admin comes from `LEDGE_BOOTSTRAP_ADMIN_KEY_ID` / `LEDGE_BOOTSTRAP_ADMIN_SECRET`:

```sh
LEDGE_BOOTSTRAP_ADMIN_KEY_ID=LKADMIN0000000000001 LEDGE_BOOTSTRAP_ADMIN_SECRET=… \
  ledge-server --storage s3://bucket/ledge --auth on --oidc-issuer https://accounts.example.com --oidc-audience ledge
curl -u "$ADMIN_KEY:$ADMIN_SECRET" -XPOST localhost:8080/api/v1/principals -H 'content-type: application/json' -d '{"name":"ci"}'
curl -u "$ADMIN_KEY:$ADMIN_SECRET" -XPOST localhost:8080/api/v1/principals/ci/keys      # secret shown once
```

The design and its measurements are in [docs/design/0001](docs/design/0001-core-data-model.md) and [docs/verification/2026-12-17-core-prototype.md](docs/verification/2026-12-17-core-prototype.md).

## Development

```sh
mise install                         # once: uv, cargo-deny, actionlint, … at the pinned versions (mise.toml)
./scripts/install-hooks.sh           # once: clean-room wall, wall lock and DCO git hooks
cargo test --workspace               # Rust
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check                     # license policy: permissive dependencies only
mise run tools:test                  # the wall's own tests, and the other tools/ suites (pytest)

# experiments backing docs/design/0001 (results: docs/verification/)
cargo run --release -p ledge-rs-core --example exp_tree
cargo run --release -p ledge-rs-core --example exp_staging_race
cargo run --release -p ledge-rs-core --features s3 --example exp_s3   # needs an S3 endpoint, e.g. RustFS

cd crates/ledge-rs-py                # Python bindings
uv sync                   # ledgers (compiled from the Rust crates) + the dev group (maturin, pytest), locked
uv run pytest tests       # uv sync again after changing Rust code: it rebuilds the extension
```

## Roadmap

The milestones are on [GitHub](https://github.com/guarapiche-labs/ledge-rs/milestones), and the current state is in [docs/status.md](docs/status.md).

1. **v0.1, the first public release:** a frozen storage format, a memory- and DoS-hardened stateless service, a tamper-evident audit log (in the logs and in the lake), a read-only web UI, and the Rust, Python and CLI clients. Before the tag: a fix for branches created from garbage-collected commits, and a documented page of consistency guarantees and limits.
2. **v0.2, real-world data:** safer concurrency (an expected-head check for `commit_changes`, idempotency keys for safe retries, visible combined commits), incremental garbage collection with checkpoints, a merge queue for busy branches, and **Delta tables on branches from delta-rs** (`deltalake-ledge`). Also governance (Object Lock, pull requests and writes in the UI), presigned and ranged reads, and zero-copy import.
3. **v0.3, ecosystem and catalogs:** ledge-server as a table catalog and commit coordinator. That means an **Iceberg REST catalog** and **Delta catalog-managed commits** (the Unity Catalog API), so engines such as Spark, Trino, DuckDB and delta-rs commit to branches without a ledge-specific client. Also an S3 gateway, async Python, and Dagster and rivers integrations.
4. **v0.4, scale:** beyond optimistic concurrency on the object store. A **transactional metadata store** (a database mode beside today's zero-dependency mode), **incremental commit records** with periodic checkpoints (storage format 2), and published load tests.
5. **v0.5 and later, compatibility and UX:** a fixed subset of the lakeFS REST API, built from the public docs and checked with third-party clients; table-level diff and time travel; pre-merge hooks; advanced merge features.

The original scope note is [docs/scope.md](docs/scope.md).

## Trademarks

The lakeFS name and logo belong to Treeverse. ledge-rs is an independent project, not affiliated with or endorsed by Treeverse. "lakeFS-compatible" describes behavior only.
