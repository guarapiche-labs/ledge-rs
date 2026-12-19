# ledge-rs

**Git-style version control for data lakes, written in Rust.** Branch, commit, diff and merge over object storage: a pipeline run writes to a branch, and a merge publishes the result to the lake only if the run succeeded.

ledge-rs is a from-scratch, clean-room reinterpretation of the ideas behind [lakeFS](https://docs.lakefs.io/), started after lakeFS moved to the Business Source License in 1.87.0. It is not a fork, and it contains no lakeFS code.

> **Status: pre-alpha, under construction.** Nothing here is usable yet. See [the roadmap](#roadmap).

## Licensing pledge

ledge-rs is dual-licensed under either of

- [MIT license](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.

> **ledge-rs will never be relicensed under a source-available or non-open-source license.**
> Contributions are accepted under the [DCO](CONTRIBUTING.md#developer-certificate-of-origin), with no CLA, so no single party holds the rights needed to relicense it.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in this project, as defined in the Apache-2.0 license, is dual-licensed as above, without any additional terms or conditions.

## The clean-room wall

ledge-rs is built only from **public documentation** and the **black-box behavior** of lakeFS releases before 1.87.0. No one working on it, human or AI, reads lakeFS source code.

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
| `crates/ledge-rs-cli` | The `ledge` command-line tool |
| `crates/ledge-rs-server` | The `ledge-server` HTTP service |
| `crates/ledge-rs-client` | HTTP client; implements the same `Repo` interface as the core |
| `crates/ledge-rs-tables` | Tabular files (CSV, TSV, Parquet, JSON lines) as Arrow, and row-level diffs |
| `crates/ledge-rs-py` | Python bindings (PyO3 + maturin), published to PyPI as `ledge-rs`, imported as `ledgers` |
| `docs/scope.md` | Project scope and milestone plan |
| `docs/adr/` | Architecture decision records |
| `docs/design/` | Design notes, each citing the public sources it was built from |
| `tools/clean-room/` | The clean-room wall engine and its tests |

## Quick look (prototype)

**Try it:** [docs/quickstart.md](docs/quickstart.md) builds everything, runs the demo notebook (bronze/silver/gold, branch, row-level diff, approve & merge) and opens the web UI on the result.

```python
import ledgers

repo = ledgers.Repository.in_memory()        # or .local(path) / .s3(bucket, prefix) / .connect(url, "sales")
repo.create_branch("run-42")
repo.commit_files("run-42", {"out/part-0.parquet": b"..."}, "run 42 outputs")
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
ledge cp -r run-43 out archive/42            # copies, moves (mv) and rm -r never copy bytes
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
./scripts/install-hooks.sh           # once: clean-room + DCO git hooks
cargo test --workspace               # Rust
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check                     # license policy: permissive dependencies only
python3 -m unittest discover -s tools/clean-room   # the wall's own tests

# experiments backing docs/design/0001 (results: docs/verification/)
cargo run --release -p ledge-rs-core --example exp_tree
cargo run --release -p ledge-rs-core --example exp_staging_race
cargo run --release -p ledge-rs-core --features s3 --example exp_s3   # needs an S3 endpoint, e.g. RustFS

cd crates/ledge-rs-py                # Python bindings
uv sync                   # ledgers (compiled from the Rust crates) + the dev group (maturin, pytest), locked
uv run pytest tests       # uv sync again after changing Rust code: it rebuilds the extension
```

## Roadmap

1. **Milestone 1: the run-branch demo.** The core library, a Rust API and a Python wheel. Pipelines in rivers and Dagster write to a branch per run, and only successful runs merge to `main`.
2. **Milestone 2: a minimal S3 gateway**, so S3-speaking tools such as delta-rs, Polars and DuckDB can write to a branch.
3. **Milestone 3: a fixed subset of the REST API**, verified against a pre-1.87.0 lakeFS run as a black box.

Details are in [docs/scope.md](docs/scope.md).

## Trademarks

The lakeFS name and logo belong to Treeverse. ledge-rs is an independent project, not affiliated with or endorsed by Treeverse. "lakeFS-compatible" describes behavior only.
