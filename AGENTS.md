# Instructions for AI agents

You are working on **ledge-rs**, a clean-room Rust reimplementation of Git-style version control for data lakes (branch, commit, diff, merge over object storage), in the spirit of lakeFS.

**Start every session by:**
1. Reading [CLEAN_ROOM.md](CLEAN_ROOM.md) and confirming the clean-room wall is active in your harness: run `echo wall-canary:HHMM` with the current time in place of `HHMM`. The wall must block it (CLEAN_ROOM.md, "Evidence"). If it doesn't, stop and tell the human.
2. Reading [docs/status.md](docs/status.md) (current state, key decisions, roadmap), [docs/architecture-review-2026-12.md](docs/architecture-review-2026-12.md) (active remediation waves), and the **Handover** section of the latest session log in `docs/sessions/`. Since going public, new logs are kept locally and gitignored ([docs/sessions/README.md](docs/sessions/README.md)). On a machine without them, use `docs/status.md`, the open issues and the open pull requests instead.
3. Checking every open pull request for unanswered review comments (including inline comments).

## Rule zero: the clean-room wall

Read [CLEAN_ROOM.md](CLEAN_ROOM.md) before doing anything else. In short:

- **Never access lakeFS source code**, from any version or by any route. That includes git clones, GitHub tree, blob, commit and diff views, source archives, Go modules, `pkg.go.dev`, client SDK packages, code search, mirrors and AI repository summaries. OpenAPI spec files count as source too, from any host.
- **Allowed:** prose docs on `docs.lakefs.io` and `lakefs.io`, the lakeFS `README` and `LICENSE`, and GitHub discussion pages (never diffs).
- **Forbidden too: lakeFS releases of any version.** No binaries, archives, container images, Helm charts or client packages, including the Apache-2.0 releases before 1.87.0 (Gian, 2026-12-22, #231).
- If a tool call is **blocked by the clean-room wall**, do not look for another route to the same information. Use the public docs, or ask the human.
- If a tool result is **redacted** by the wall, disregard it completely and tell the human.
- If you realise you may have seen lakeFS source, **stop and tell the human** (see "If something gets through" in CLEAN_ROOM.md).
- Check that the wall is active in your harness (see "Setting up your harness" in CLEAN_ROOM.md). If it is not, tell the human before you do any research.
- **Keep the main checkout on a branch that has `tools/clean-room/lock.py`.** The harness adapters fail closed without it, so checking out an older commit blocks every agent tool call. Do work on such branches in a separate `git worktree add /tmp/<name> <branch>` (#245).
- Never weaken, bypass or disable `tools/clean-room/` or its adapters. Changes there need explicit human approval and must keep or add test cases. The wall's files are locked against agents (`tools/clean-room/lock.py`). An agent can only change them while Gian has unlocked the wall with his signing key (CLEAN_ROOM.md, "Changing the wall"). If a change is blocked by the wall lock, ask him; never try another route.

## Working agreements

1. **Consult before executing** a new step or changing tools/approach (e.g. Podman vs Docker), unless the human explicitly authorized autonomous execution of an agreed queue. **Never merge pull requests, never push directly to `main`, never spend money, never publish packages, and never cancel running CI workflows.** Fail-closed harness hooks (`tools/guardrails/workflow.py` across `.agents/`, `.claude/` and `.pi/`) enforce these boundaries alongside `tools/clean-room/wall.py`; never weaken, bypass or disable either engine.
2. **Work comes from GitHub Issues.**
   - Issues labelled **`decision`** require Gian's answer before implementation starts.
   - Claim an issue before starting: assign it to `gfvioli`, comment on the issue, and update the org board (`GH_TOKEN=$(~/.local/bin/gh-app-token) python3 scripts/board.py status <N> "In progress"`).
   - One issue per PR where possible (`Closes #n`). File follow-ups and new ideas as **new issues** (with `P1`–`P3`, `size: S/M/L`, `area: …`, milestone, and `scripts/board.py add`), not as edits to `docs/status.md`.
   - **Wave discipline & no stacked PRs:** Always branch from `main` (`git checkout main && git pull --ff-only`). Group concurrent work into **conflict-free waves of 2–4 orthogonal PRs** touching disjoint crates rather than opening 20+ overlapping PRs. If a PR ever must be stacked, retarget and rebase it onto `main` after its base merges and before merging it.
3. **Design before code (Architect vs. Implementer operating modes).**
   - For localized `size: S` fixes with a settled design, one session wears both hats sequentially (failing regression test → fix → local verification → PR).
   - For non-trivial (`size: M–L`), cross-cutting, format, or security changes, separate **Architect mode** (audits failure modes, concurrency and resource bounds; authors/updates `docs/design/` and any `Proposed` ADR; plans orthogonal waves; **writes zero production code**) from **Implementer mode** (executes approved scope and stops/escalates rather than inventing cross-cutting architecture mid-PR).
   - Non-trivial behavior starts as a living design note in `docs/design/` (copy `TEMPLATE.md`), with a mandatory **Sources** section citing the public pages its behavior came from.
   - Architectural decisions go in `docs/adr/` written as `- **Status:** Proposed`. Never edit an ADR status to `Accepted` by hand; `.github/workflows/adr-accept.yml` marks it accepted automatically on approval/merge. Security designs wait for human approval before code.
4. **Commits: strict human-vs-agent signing isolation, DCO sign-off and `required_signatures`.**
   - Human maintainers sign their own commits personally with a passphrase-protected SSH signing key (`commit.gpgsign = true`). **Agents must never sign commits on Gian's behalf or author commits under Gian's personal name/email.**
   - Locally, agents run **every commit-creating git command through `git agent <subcommand>`**: `commit`, `rebase`, `cherry-pick`, `revert`, `merge`, `am` and `pull`. It runs them as committer `gfvioli-piagent[bot]` with signing disabled, signing programs replaced by `false` (so a stray `-S` fails instead of using Gian's key) and `SSH_AUTH_SOCK=""`. It adds DCO `-s` to `commit`, `revert` and `cherry-pick`. The raw forms are blocked by `tools/guardrails/workflow.py`, except `git pull --ff-only` and `git merge --ff-only`, which create no commits. `git agent-commit` is an alias for `git agent commit`. Use Conventional Commit subjects (`feat(core): ...`, `fix(ui): ...`, `docs: ...`, `ci: ...`):
     ```sh
     git agent commit -m "feat(core): ..."
     git agent rebase origin/main            # also --continue / --abort / --skip
     git agent cherry-pick <sha>
     git agent revert <sha>
     ```
   - Rebase and cherry-pick keep the original author. If an agent rewrites one of Gian's commits, it becomes unsigned, and `git agent-push` refuses to publish it as the bot. Ask Gian to re-sign it instead.
   - Never print, read or log private keys or tokens (`~/.ssh/`, `~/.config/gfvioli-piagent/`).
5. **Pull requests & GitHub-signed bot pushes (`git agent-push`).**
   - Agents push feature branches exclusively via **`git agent-push`** (or `git agent-push --force-with-lease` after rebasing; raw `git push` is blocked by `tools/guardrails/workflow.py`). `git agent-push` uses `~/.local/bin/gh-app-token` and GitHub's Git Database API to cryptographically sign every commit on GitHub **as `gfvioli-piagent[bot]` (`Verified`)** (satisfying `main`'s `required_signatures` across all merge strategies), then open PRs with the App token so Gian can review and approve them:
     ```sh
     git agent-push
     GH_TOKEN=$(~/.local/bin/gh-app-token) gh pr create --title "…" --body-file /tmp/pr.md
     ```
   - Write PR descriptions in the **third person**, link repository files using **absolute permalinks to the commit SHA** (relative links break under `/pull/`), include a *"Decisions made during this PR"* section when relevant, and include the clean-room attestation.
6. **Code and test discipline.**
   - Rust crates use `#![forbid(unsafe_code)]` everywhere except `ledge-rs-py` (PyO3-generated glue).
   - Dependencies must be permissively licensed (`cargo deny check` enforces `deny.toml`; widening it requires an ADR).
   - Reproduce every bug in a regression test before fixing it, and stress concurrency/race tests across multiple seeds in both debug and release modes.
7. **Verify locally before spending CI minutes (#114).**
   - **Tools come from mise, locally and in CI.** [`mise.toml`](mise.toml) pins `actionlint`, `shellcheck`, `cargo-deny`, `helm`, `kubeconform`, `uv`, `kind`, `kubectl` and `cargo-llvm-cov`, and [`mise.lock`](mise.lock) holds their download URLs and checksums for Linux and macOS. `mise install` sets them up locally. The workflows install the same versions with `jdx/mise-action`, so a version is administered in one place. Rust is pinned by `rust-toolchain.toml`. To add or bump a tool, edit `mise.toml`, run `mise lock --platform linux-x64,linux-arm64,macos-arm64,macos-x64`, and commit both files. Don't add `setup-*` actions or one-off downloads for these tools.
   - Run all checks locally (using `-j 4` on 14 GB machines so DataFusion/Arrow builds stay memory-safe) and push a finished branch **once**:
     ```sh
     cargo fmt --all && cargo clippy -j 4 --workspace --all-targets --all-features --locked -- -D warnings
     cargo test -j 4 --workspace --all-features --locked
     cargo deny check
     mise run tools:test && python3 tools/clean-room/wall.py scan
     uv sync --project crates/ledge-rs-py --extra demo --extra fsspec && uv run --project crates/ledge-rs-py --no-sync pytest -q crates/ledge-rs-py/tests
     ```
   - **Docs site (#71):** `mise run docs` (the link check and `zensical build --strict --clean`; `mise run docs:serve` to preview; `mise run docs:versions` builds the versioned site CI deploys: `dev/`, one `X.Y/` per release tag, `latest/`, `versions.json`). Its Python tools are the `docs` dependency group of `crates/ledge-rs-py/pyproject.toml`, locked with hashes in its `uv.lock`, and installed into `.venv-docs/`. Links from `docs/` to anything outside it, or to a page the site leaves out (`exclude_docs` in `zensical.toml`), must be absolute GitHub URLs. A changed Python doc comment in `crates/ledge-rs-py/src` needs `crates/ledge-rs-py/tools/sync_stub_docs.py` (a pytest checks the stub).
   - **Tool tests and coverage (#316):** `mise run tools:test` runs every suite under `tools/` with pytest, from the locked `tools` group of `crates/ledge-rs-py/pyproject.toml`, installed into `.venv-tools/`. Write new tool tests in pytest style (plain functions, `parametrize`, fixtures). The wall's engines (`wall.py`, `lock.py`, `workflow.py`) must stay standard-library only, and `tools/test_engines_stdlib.py` checks it. `mise run coverage` measures Rust coverage as CI's `coverage` job does (`cargo llvm-cov`; needs `rustup component add llvm-tools`; set `CARGO_BUILD_JOBS=4` on 14 GB machines). It prints a summary per crate and writes the HTML report to `target/llvm-cov/html/`. There is no threshold yet.
   - **API changes:** `LEDGE_UPDATE_OPENAPI=1 cargo test -p ledge-rs-server --test openapi` and validate `docs/api/openapi.json` with `openapi-spec-validator`.
   - **Workflows:** validate with `actionlint`, which runs `shellcheck` on every `run:` script (both from `mise.toml`). Don't turn it off with `-shellcheck=`: #216 found CI checks that could never fail that way. Pin every action to a full commit SHA with its version as a comment (`uses: owner/repo@<sha> # v1.2.3`); `tools/workflows/pins.py` enforces it, and Dependabot updates both (#285).
   - **Helm chart / containers:** validate with `helm lint` + `kubeconform` (both from `mise.toml`, mirroring `.github/workflows/k8s.yml`'s `chart` job) and rootless `podman`.
   - **After any merge to `main`, re-check open PRs for conflicts** (`gh pr list --json number,mergeable`). Rebase (`git fetch origin && git agent rebase origin/main`), re-run the checks, `git agent-push --force-with-lease`, and update the SHA permalinks in the PR body.
8. **Invariants that are easy to break.**
   - **Storage format:** `FORMAT = 1` is frozen ([ADR 0010](docs/adr/0010-storage-format-v1.md)). If `format_v1` tests fail, the change breaks existing repositories: it needs `format = 2` and an ADR. **Never regenerate the golden fixture to make a test pass.**
   - **`Repo` trait:** a new method needs both backends (`Repository`, `RemoteRepository`) and a case in `crates/ledge-rs-client/tests/conformance.rs`. Large objects go through the streaming methods, never whole-buffer `get` or `put`.
   - **Audit log (design 0012):** a core operation that moves a branch or tag must call `emit(...)` after its CAS succeeds. A mutating server handler must build its handle with `repo_as` (it carries the request context). A new admin route must be added to `audit::admin_action`.
   - **Chart:** every new value goes into `values.yaml` **and** `values.schema.json`. The schema is strict, so Helm refuses unknown keys.
   - **Release and publishing** are gated on the repository being public (#25). It has been public since 2026-12-22, so a merged release PR and its `v*` tag publish for real. Don't remove those gates. CodeQL, secret scanning and push protection are free on public repositories.
   - **Bot token limits:** the GitHub App token can't re-run workflows or read security or billing settings. Ask Gian to re-run, or use his `gh` login for **read-only** queries only.
   - **UI screenshots:** `ledge --repo <dir> ui --listen 127.0.0.1:8099`, then `google-chrome --user-data-dir=$(mktemp -d) --headless=new --screenshot=… --window-size=1440,900 <url>`. Stop the previous `ledge ui` first; a stale process keeps the port and serves old code. Use a fresh profile (`--user-data-dir`) every time: the default profile caches `style.css` for five minutes, so screenshots can show the old stylesheet. Stop the server by its PID, not with `pkill -f`, which also matches the shell that runs it.

## Map

- `crates/ledge-rs-core`: the core library, and the only place versioning logic lives.
- `crates/ledge-rs-server`: the stateless `ledge-server` HTTP service (REST API, OIDC, service principals, RBAC, `/ui`).
- `crates/ledge-rs-client`: HTTP client implementing `ledge_rs_core::Repo`.
- `crates/ledge-rs-cli`: the `ledge` binary, a thin layer over `Repo` (embedded or remote).
- `crates/ledge-rs-ui`: server-rendered Web UI (`maud`) and read-only SQL engine (DataFusion, feature `sql`).
- `crates/ledge-rs-tables`: tabular files as Arrow and multiset row-level diffs (shared by UI, CLI and Python).
- `crates/ledge-rs-py`: PyO3 bindings, published to PyPI as `ledge-rs-py` and imported as `ledgers` (plus `ledge://` `fsspec`).
- `docs/status.md`: concise live state, decisions and roadmap pointers.
- `docs/architecture-review-2026-12.md`: architectural audit tracker and `v0.1` execution waves.
- `docs/adr/`: architecture decision records. `docs/design/`: living design notes. `docs/verification/`: protocol and benchmark findings. `docs/sessions/`: session logs (sessions 2–8 published; later ones local and gitignored).
- `docs/releasing.md`, `docs/verifying-releases.md`, `docs/going-public.md`: the release pipeline, how users verify artifacts, and Gian's checklist for going public.
- `crates/ledge-rs-core/tests/fixtures/format-v1/`: the golden `FORMAT = 1` repository (never regenerate; see 8.).
