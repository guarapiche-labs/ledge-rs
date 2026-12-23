# Contributing to ledge-rs

Thanks for your interest. Everyone taking part follows the [code of conduct](CODE_OF_CONDUCT.md). Security problems go to the private channel in [SECURITY.md](SECURITY.md), never to a public issue.

There are two rules that make ledge-rs what it is. Please read both before you start.

## 1. The clean-room wall

ledge-rs is written without ever looking at lakeFS source code. Read [CLEAN_ROOM.md](CLEAN_ROOM.md). Every pull request includes this attestation, which is in the pull request template:

> I have not read lakeFS source code (any version) or used a lakeFS release while working on this change, no lakeFS source was given to any AI tool used for it, and the clean-room wall was active in every agent harness I used.

AI-assisted contributions are welcome. The same rules apply to the tools you use. If you use an agent harness without a clean-room adapter, you are responsible for keeping lakeFS source out of its context.

The wall's own files (`tools/clean-room/`, `tools/guardrails/`, the harness adapters in `.pi/`, `.claude/` and `.agents/`, `.githooks/`, `CLEAN_ROOM.md` and `.github/CODEOWNERS`) are **locked against AI agents**: the harness hooks and the git hooks refuse an agent's change to them unless a maintainer has unlocked the wall with a signed override (CLEAN_ROOM.md, "Changing the wall"). If you change them, make the edit yourself; your own commits aren't affected.

## 2. Developer Certificate of Origin

ledge-rs uses the [Developer Certificate of Origin 1.1](https://developercertificate.org/) instead of a CLA. You keep your copyright. By signing off, you certify that you wrote the change, or otherwise have the right to submit it, under the project's licenses.

Sign off every commit:

```sh
git commit -s -m "feat(core): add three-way merge"
# adds: Signed-off-by: Your Name <you@example.com>
```

CI rejects pull requests with commits that are not signed off (the only exception is Dependabot's dependency-update PRs, which can't sign off). `./scripts/install-hooks.sh` installs a local hook that catches this before you push.

## Licensing of contributions

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in ledge-rs, as defined in the Apache-2.0 license, is dual-licensed under MIT OR Apache-2.0, without any additional terms or conditions.

ledge-rs will never be relicensed under a source-available or non-open-source license. Because there is no CLA, a relicense would need the agreement of every contributor.

## Workflow

0. Work is tracked in [GitHub Issues](https://github.com/guarapiche-labs/ledge-rs/issues) (labels `P1`–`P3`, `size: …`, `area: …`; milestones for the roadmap). [`good first issue`](https://github.com/guarapiche-labs/ledge-rs/issues?q=is%3Aopen+label%3A%22good+first+issue%22) is a good place to start. **Assign yourself to an issue (or comment on it) before you start**, so nobody duplicates work. Unassigned issues are free to take; issues labelled `decision` need a maintainer's answer first. New ideas go in a new issue. Reference the issue in your PR (`Closes #n`).
1. For non-trivial behavior, write or update a design note in `docs/design/` first (copy `TEMPLATE.md`), citing the public sources it came from. Architectural decisions go in `docs/adr/` as `Proposed`.
2. Run `./scripts/install-hooks.sh` once (sign-off and clean-room checks before each commit).
3. Keep pull requests small: one issue per PR where possible.

## Development setup

- **Rust:** stable, through [rustup](https://rustup.rs) (`rust-toolchain.toml` selects it). DataFusion and Arrow are large: on machines with 16 GB of RAM or less, build with `-j 4`.
- **Other tools:** [mise](https://mise.jdx.dev). `mise install` in the repository root installs the versions pinned in `mise.toml` (checksums in `mise.lock`): `uv`, `cargo-deny`, `actionlint` and `shellcheck` (workflows), `helm` and `kubeconform` (the chart), `kind` and `kubectl` (the end-to-end test). CI installs the same versions from the same files. You can also install them another way, at the same versions.
- **Python bindings** (`crates/ledge-rs-py`): [uv](https://docs.astral.sh/uv/). `uv sync --project crates/ledge-rs-py --extra demo --extra fsspec` builds the extension module into a virtual environment.
- **Object stores for tests:** most tests use in-memory and local stores. The S3 and Azure suites run against RustFS and Azurite in containers (`podman` or Docker) and are skipped when their environment variables are not set; see `.github/workflows/ci.yml`.

[docs/quickstart.md](docs/quickstart.md) walks through the CLI, the Python demo and the web UI.

## Checks before you push

CI runs the same checks; running them locally first saves a round trip.

```sh
cargo fmt --all
cargo clippy -j 4 --workspace --all-targets --all-features --locked -- -D warnings
cargo test -j 4 --workspace --all-features --locked
cargo deny check
python3 -m unittest discover -s tools/clean-room && python3 tools/clean-room/wall.py scan
python3 -m unittest discover -s tools/adr && python3 -m unittest discover -s tools/guardrails && python3 -m unittest discover -s tools/brand && python3 -m unittest discover -s tools/release
uv run --project crates/ledge-rs-py --no-sync pytest -q crates/ledge-rs-py/tests
```

If you change the docs, `mise run docs` checks the links that leave `docs/` and builds the site into `site/` as CI does; `mise run docs:serve` previews it. If you change a Python doc comment in `crates/ledge-rs-py/src`, run `crates/ledge-rs-py/tools/sync_stub_docs.py` to copy it into the type stub, which the site reads.

If you change a workflow, run `actionlint` (it runs `shellcheck` on the scripts). If you change the chart, run `helm lint deploy/helm/ledge` with the values in `.github/workflows/k8s.yml`'s `chart` job.

If you change the HTTP API, regenerate the OpenAPI snapshot with `LEDGE_UPDATE_OPENAPI=1 cargo test -p ledge-rs-server --test openapi`.

## Code guidelines

- Versioning logic lives in `ledge-rs-core` only; the server, client, CLI, UI and Python bindings are thin layers over the `Repo` interface.
- `#![forbid(unsafe_code)]` in every crate except the PyO3 bindings.
- New dependencies must be permissively licensed (`deny.toml`); widening the list needs an ADR.
- Fix a bug by first adding a test that reproduces it. Concurrency changes need stress tests run with several seeds, in debug and release builds.
- Commit subjects follow [Conventional Commits](https://www.conventionalcommits.org) (`feat(core): …`, `fix(ui): …`, `docs: …`).

## Reporting bugs and asking for features

Use the [issue templates](https://github.com/guarapiche-labs/ledge-rs/issues/new/choose). For a bug, include the version, how ledge runs (embedded, `ledge-server`, Helm), the object store, and the smallest steps that reproduce it.
