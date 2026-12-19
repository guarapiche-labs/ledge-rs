# Instructions for AI agents

You are working on **ledge-rs**, a clean-room Rust reimplementation of Git-style version control for data lakes (branch, commit, diff, merge over object storage), in the spirit of lakeFS.

**Start every session by reading [docs/status.md](docs/status.md)**: current state, decisions, working rules (consult before executing; PRs via the bot) and the plan.

## Rule zero: the clean-room wall

Read [CLEAN_ROOM.md](CLEAN_ROOM.md) before doing anything else. In short:

- **Never access lakeFS source code**, from any version or by any route. That includes git clones, GitHub tree, blob, commit and diff views, source archives, Go modules, `pkg.go.dev`, client SDK packages, code search, mirrors and AI repository summaries. OpenAPI spec files count as source too, from any host.
- **Allowed:** prose docs on `docs.lakefs.io` and `lakefs.io`, the lakeFS `README` and `LICENSE`, GitHub discussion pages (never diffs), and black-box runs (network behavior only) of official lakeFS releases **before 1.87.0**.
- If a tool call is **blocked by the clean-room wall**, do not look for another route to the same information. Use the public docs, or ask the human.
- If a tool result is **redacted** by the wall, disregard it completely and tell the human.
- If you realise you may have seen lakeFS source, **stop and tell the human** (see "If something gets through" in CLEAN_ROOM.md).
- Check that the wall is active in your harness (see "Setting up your harness" in CLEAN_ROOM.md). If it is not, tell the human before you do any research.
- Never weaken, bypass or disable `tools/clean-room/` or its adapters. Changes there need explicit human approval and must keep or add test cases.

## Working agreements

- **Work comes from GitHub Issues.** Assign the issue (to your human, or note it in a comment) before starting, reference it in the PR (`Closes #n`), and file follow-ups as new issues, not as edits to `docs/status.md`.
- **Design before code.** A non-trivial behavior starts as a design note in `docs/design/` (copy `TEMPLATE.md`). Its **Sources** section cites the public pages the behavior came from. Decisions go in `docs/adr/`.
- **Commits are signed off** (`git commit -s`, DCO). Use Conventional Commit style subjects (`feat(core): ...`, `docs: ...`, `chore: ...`).
- **Dependencies must be permissively licensed.** `cargo deny check` enforces the allow-list in `deny.toml`. Do not widen it without an ADR.
- **Before you finish a change**, run:
  ```sh
  cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
  cargo deny check
  python3 -m unittest discover -s tools/clean-room && python3 tools/clean-room/wall.py scan
  ```
- **CI minutes cost money while the repository is private (#114).** Every push to a PR re-runs CI, so run the checks above locally first and push a finished branch once, not a series of fix-ups.
- Core and CLI crates use `#![forbid(unsafe_code)]`. Only `ledge-rs-py` may contain (PyO3-generated) unsafe code.

## Map

- `crates/ledge-rs-core`: the library, and the only place versioning logic lives.
- `crates/ledge-rs-cli`: the `ledge` binary, a thin layer over core.
- `crates/ledge-rs-tables`: tabular files as Arrow and row-level diffs (UI, CLI and Python share it).
- `crates/ledge-rs-py`: PyO3 bindings, published to PyPI as `ledge-rs` and imported as `ledgers`; a thin layer over core.
- `docs/status.md`: where we are, rules, roadmap and backlog. `docs/scope.md`: original scope and milestones. `docs/adr/`: decisions. `docs/design/`: design notes. `docs/verification/`: experiments that back decisions.
