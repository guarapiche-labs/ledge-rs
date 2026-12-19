# Project status and plan

**Read this first** when starting a new session, then [AGENTS.md](../AGENTS.md) and [CLEAN_ROOM.md](../CLEAN_ROOM.md).
Last updated: 2026-12-19 (end of session 3). **After a restart, read "Session 3", then go to "Next: autonomous work queue".**

**The backlog lives in [GitHub Issues](https://github.com/guarapiche-labs/ledge-rs/issues)** (labels for priority, size and area; milestones for the roadmap). This file holds the narrative: state, decisions, working rules and session logs. See section 4.

## 1. Where we are

ledge-rs is a clean-room, permissively licensed (MIT OR Apache-2.0) reimplementation of Git-style version control for data lakes. It is a stateless HTTP service on Kubernetes, plus Rust and Python APIs. Orchestrator integrations (Dagster and rivers IO managers) live in **other repositories**; this repo stays small.

| Area | State | Where |
| --- | --- | --- |
| Core data model | Done, measured | [design 0001](design/0001-core-data-model.md), [findings](verification/2026-12-17-core-prototype.md) |
| Core features | branches, tags, staging, commit, `commit_changes` (batch), diff, 3-way merge (fail/source-wins/dest-wins), ref expressions (`~N`, `^N`, id prefixes), reset / reset --hard / revert, author vs committer, branch protection, streaming I/O, ranged reads, filesystem operations (metadata-only copy/move, recursive delete, directory listing), path history, signed commits, `fsck`, GC of data and staging tokens | `crates/ledge-rs-core`; designs [0006](design/0006-filesystem-operations.md)–[0008](design/0008-path-history.md), [ADR 0009](adr/0009-signed-commits.md) |
| Stores | S3 (AWS, RustFS), Azure Blob / ADLS Gen2 (`az://`, #105), local directory with CAS (`LocalStore`), in-memory | `location::parse` |
| CLI `ledge` | git-style commands, `--json`, embedded or `LEDGE_REPO=https://server/<repo>`; `log -- path`, `diff --rows`, `fsck`, `verify` | `crates/ledge-rs-cli` |
| Service `ledge-server` | git-style REST API, RFC 9457 errors, HTTP `Range`, OIDC (with group bindings) + service principals with access keys, **RBAC** (reader/writer/maintainer/admin per repository, `ledge access`), record-integrity MACs, signed commits, OpenAPI 3.1 at `/api/v1/openapi.json`, metrics, probes | [design 0002](design/0002-service.md), [ADR 0008](adr/0008-rbac-roles-and-scopes.md), [errors](errors.md), [openapi.json](api/openapi.json) |
| Public APIs | `Repo` trait, with an embedded and an HTTP backend; Rust `ledge-rs-client`; Python `ledgers` (`Repository` and `Catalog`: `in_memory`/`local`/`s3`/`azure`/`connect`), `repo.diff_rows` (Arrow), `ledge://` fsspec filesystem; `ledge-rs-tables` (Arrow tables, row diffs) | conformance suite: `crates/ledge-rs-client/tests/conformance.rs`; demo `examples/python/demo.py`; designs [0009](design/0009-row-diffs.md), [0010](design/0010-fsspec.md) |
| Web UI | read-only: browse, git-style and row-level diffs, file history, SQL (DataFusion); `/ui` on the server, `ledge ui` locally. **Layout v1 accepted, not implemented yet** (#97) | [design 0003](design/0003-web-ui.md), `crates/ledge-rs-ui` |
| Security | RBAC (ADR 0008) with OIDC groups; `fsck` (design 0007); signed commits (ADR 0009); record-integrity MACs; storage-protection and backup guides ([securing-storage](securing-storage.md), [backup-restore](backup-restore.md)); still to do: audit log (design 0012, draft), Object Lock #36, UI writes #30 | [0004](design/0004-storage-protection.md), [0005](design/0005-rbac.md) |
| Packaging | distroless image `ghcr.io/guarapiche-labs/ledge-rs` (amd64+arm64, SBOM, provenance; **first published 2026-12-19** from `7f0a6ba`), Helm chart `deploy/helm/ledge` (workload identity, monitoring pack), kind e2e in CI, Dependabot weekly | [deploying](deploying.md), `.github/workflows/k8s.yml` |
| Clean-room wall | enforced for pi, Claude Code, Antigravity, git hooks and CI | [CLEAN_ROOM.md](../CLEAN_ROOM.md) |

**Milestone 1** (core + Rust/Python APIs): done, except that the demo moved to the integration repos.

**Service plan steps 1–5:** done.

## 2. Decisions so far

- **ADRs:** [0001 license](adr/0001-dual-license.md) · [0002 clean-room wall](adr/0002-clean-room-wall.md) · [0003 naming](adr/0003-naming.md) (+ `import ledgers`) · [0004 metadata in object storage](adr/0004-metadata-in-object-storage.md) · [0005 RustFS](adr/0005-test-object-store.md) · [0006 CDLA root certs](adr/0006-cdla-permissive-root-certs.md) · [0007 rsa advisory](adr/0007-rsa-advisory-for-jwt-verification.md) · [0008 RBAC](adr/0008-rbac-roles-and-scopes.md) · [0009 signed commits](adr/0009-signed-commits.md). All are Accepted.
- **Merges** only go into clean branches. **Branch protection** is on by default for `main` and configurable.
- **lakeFS** is only ever run as a black box, releases < 1.87.0, network behavior only. **No OpenAPI spec files** from lakeFS, from any source.
- **Service API:** git vocabulary as REST, not git's wire protocol.
- **Auth:** OIDC + ledge service principals with access keys; RBAC with four fixed roles (ADR 0008).
- **Large objects:** streamed through the server in v1; presigned URLs for reads, then writes, later. *When* is undecided.
- **Cost:** stay free where possible. The one paid option under consideration is a GitHub Team org. Ask before anything that costs money.
- **GitHub org:** `guarapiche-labs` (since 2026-12-18), with 50,000 Actions minutes a month. Going public is still open (#24).

## 3. Working rules (humans and agents)

1. **Consult before executing** a new step, or before changing tools or approach (e.g. Docker vs Podman). Propose, then wait for a go.
2. **PRs are opened by the bot** so Gian can approve them (from his phone):
   ```sh
   git push -u origin <branch>
   GH_TOKEN=$(gh-app-token) gh pr create --title "…" --body-file /tmp/pr.md   # or gh api … POST /pulls
   ```
   The token script is `~/.local/bin/gh-app-token`; its config is in `~/.config/gfvioli-piagent/` (app id 6271189, installation 194177587, private key). Never print the key or tokens. Commits stay authored and signed off (`-s`) by Gian, and are **cryptographically signed** with the agent's SSH signing key (required on `main`; see session 3, "Process changes").
3. **PR descriptions:**
   - Link everything (ADRs, design notes, findings) with **absolute permalinks to the commit SHA**. Relative links in PR bodies resolve against `/pull/` and break.
   - Write in the third person.
   - Include a "Decisions made during this PR" section when relevant.
   - Include the clean-room attestation.
4. **Avoid stacked PRs.** Prefer independent PRs against `main`. If one must be stacked, then after the base PR merges, **retarget it to `main` and rebase it onto `main` before it is merged**. Deleting the base branch first auto-closes it (#4). Merging it while it still targets the old base lands it on that branch, not `main` (#16, re-landed as #18).
5. **Merging:** Gian approves and merges. Every commit must be signed (ruleset), or the PR is blocked. Security decisions (ADRs, advisories) are never merged before approval. ADRs are written as **Proposed**; approving the PR marks them **Accepted** automatically (`.github/workflows/adr-accept.yml`, #84), so nobody edits the status by hand.
6. **Verify locally before spending CI minutes.** Rust: `cargo fmt/clippy/test`, `cargo deny`. Containers: Podman. Chart: `helm lint` + kubeconform. Kind can't run locally (rootless Podman would need `Delegate=yes`, which requires sudo).
7. **Test discipline:** reproduce a bug in a test before fixing it, and stress race tests (release and debug, many runs).
8. **Work comes from issues.**
   - **Assign yourself** to an issue before starting, so two people (or agents) never take the same item. Unassigned plus the right milestone means free to take.
   - One issue per PR where possible, with `Closes #n` in the PR body.
   - New ideas and follow-ups become **new issues** (labels `P1`–`P3`, `size: S/M/L`, `area: …`; a milestone if it is clear), not edits to this file.
   - Issues labelled **`decision`** need Gian's answer before work starts.

**Environment:**
- Rust stable 1.100.
- Podman rootless; Docker needs Gian to log in again (docker group).
- For a local S3: the RustFS static binary (`gh release download 1.0.7 -R rustfs/rustfs`).
- CI minutes: the `guarapiche-labs` org has **50,000/month**, but 2,000 went in two days on the private repo; cutting usage is #114. Each kind e2e run takes about 9–20 min. **Run every check locally and push a finished branch once** (AGENTS.md).

## Session 2 (2026-12-18)

Gian reprioritised at the start: **web UI and a Python demo first**, then **storage protection** and an **RBAC plan**. The session-1 plan items (a)–(c) moved back; they are now issues #19–#21.

### PRs

| PR | What | State |
| --- | --- | --- |
| #15 | Multi-repository catalogs and the Python demo | merged |
| #16 → #18 | Web UI (+ build fix). #16 merged into its stacked base by mistake; **re-landed as #18** | merged |
| #17 | Design drafts 0004 (storage protection) and 0005 (RBAC) | merged |
| #75 | Backlog moved to GitHub Issues; issue templates; working rules 4 and 8 | merged |
| #76 | RBAC and storage protection move to v0.1 | merged |
| #77 | Image license label `MIT OR Apache-2.0` (#22) | merged |
| #78 | [ADR 0008](adr/0008-rbac-roles-and-scopes.md): RBAC roles and scopes (#27) | merged |
| #79 | **RBAC** (#28) | merged |
| #82 | [Securing the storage](securing-storage.md) guide (#33) | merged |
| #85 | CI: cached dependency layer (cargo-chef), `ci` profile, skip docs-only pushes (#83) | merged |
| #86 | CI: ADRs marked Accepted automatically on approval (#84) | merged |
| #87 | **OpenAPI 3.1** document (#19) | merged |
| #88 | Status for the end of session 2 | merged |
| #90 | Quickstart (`docs/quickstart.md`) and Python dependency management (`demo` extra, `dev` group, `uv.lock`) (#89, #93) | merged |
| #92 | Storage isolation levels A/B/C (dedicated account, container/bucket, prefix) (#91) | merged |
| #94 | ADRs vs design notes, written down | merged |
| #96 | e2e flake: `curl \| grep -q` under pipefail (#95) | open |
| (this PR) | Work queue for after the context restart; `scripts/board.py`; issues #97–#102 filed | open |

**Backlog migration:** 17 labels (`P1`–`P3`, `size: S/M/L`, `area: …`, `decision`, `epic`), 4 milestones (v0.1–v0.4+), 53 issues (#19–#71) and 3 epics (#72–#74), later turned into GitHub **sub-issues**. New issues filed during the session: #80 (client error prefix), #81 (Azure storage), #83 (CI build time), #84 (ADR automation).

### What was built

**Catalog and Python (#15)**
- `Catalog` moved from `ledge-rs-server` to `ledge-rs-core`, with `with_committer`. One storage root holds many repositories at `<root>/repos/<name>/`; listing that prefix is the catalog.
- **Answer to "several repos in one instance?"** The server already had this. Python now has it too.
- Python `ledgers.Catalog`:
  - opened with `in_memory` / `local` / `s3` / `connect`;
  - methods `repos()`, `create_repo()`, `repo()`, `delete_repo()` and `in`;
  - the same API embedded and over HTTP;
  - a directory created here is exactly what `ledge-server --storage <dir>` and `ledge ui` serve.
- `examples/python/demo.py`, a marimo notebook:
  1. bronze/silver/gold repos;
  2. an initial load through a branch, because `main` is protected;
  3. a branch with a new file plus added and deleted rows;
  4. file- and row-level diffs (Polars);
  5. an **Approve & merge** button.

  It also runs as a script. CI runs it (`tests/test_demo.py`) and runs `marimo check` on it.

**Web UI (#16, [design 0003](design/0003-web-ui.md))**
- New crate `ledge-rs-ui`: server-rendered Rust (`maud`), no JavaScript, look inspired by rivers (our own CSS).
- Pages: repositories, branches, files, file view, download, commits, commit, compare, **file history**, SQL.
- **Diffs:**
  - unified text diffs;
  - **multiset row diffs** for CSV/TSV/Parquet/JSON lines (duplicates numbered before `EXCEPT`, because DataFusion's `EXCEPT ALL` dropped duplicates);
  - a size summary for binaries.
- **SQL:** Apache DataFusion, behind the default `sql` feature.
  - Clicking a tabular file runs `SELECT * FROM <table> LIMIT 20`.
  - The ref accepts any expression (`main~3`, a commit id).
  - Read-only: one `SELECT`/`WITH`/`EXPLAIN`; DDL, DML, `COPY` and `SET` are rejected (tested).
  - Capped at 512 MiB memory, 256 MiB input and 1,000 rows.
- **Pipeline runs:** the file view and SQL tables show **when a file was last committed** and by which commit. The history page lists each version, with "Query" at that version and "Diff vs previous".
- **Server (`/ui`):**
  - sign-in with an access key or OIDC token;
  - a signed `HttpOnly` / `SameSite=Strict` / `Secure` session cookie (`LEDGE_SESSION_KEY`, 8 h);
  - the redirect after sign-in stays inside `/ui`;
  - the cookie is not an API credential.
- **CLI:** `ledge --repo <dir|s3://…> ui` serves one repository or a catalog locally.
- **Build fix:** dependencies are built without debug info (`[profile.dev.package."*"] debug = false`). With full debug info, DataFusion filled the CI runner disk ("No space left on device") and needed more than 14 GB of RAM to link locally (that crashed the session). `target/` went from ~56 GB to ~5 GB, and a full test run now peaks at about 2 GB.

**Security design (#17, drafts for review)**
- [0004 storage protection](design/0004-storage-protection.md): five layers.
  - **Principle:** storage only sees ledge's own identity, so author and committer are ledge-internal and must be tamper-evident.
  - **Layer 1, isolation:** a deny-all-but-ledge bucket policy, KMS, an SCP; on Azure, shared keys off, deny assignments and PIM.
  - **Layer 2, immutability:** Object Lock / immutable blobs on the write-once prefixes; refs rely on versioning.
  - **Layer 3, detection:** `ledge fsck`.
  - **Layer 4, attribution:** signed commits, principal/policy MACs, an audit log.
  - **Layer 5, recovery:** cross-account replication.
  - **lakeFS** (from its public install docs) leaves this to cloud IAM.
- [0005 RBAC plan](design/0005-rbac.md):
  - roles reader/writer/maintainer/admin, granted to users, OIDC groups and service principals, globally or per repository (globs);
  - a single `authorize()` with a route-coverage test;
  - merging into protected branches requires maintainer (the hook for pull requests);
  - six steps and four open questions.

**RBAC (#78, #79; [ADR 0008](adr/0008-rbac-roles-and-scopes.md))**
- **Roles** `reader` < `writer` < `maintainer` < `admin`, bound to users, OIDC groups (claim read in #29) or service principals, at `*` or a repository glob. Highest match wins; no deny rules.
- **No binding, no access:** unreadable repositories are hidden (filtered lists, 404). `writer` changes unprotected branches; `maintainer` also acts on protected ones; `admin` handles settings, GC and deletion. **Global** admins (admin flag, bootstrap admin, `LEDGE_ADMINS`, or `admin` at `*`) manage principals and bindings and create repositories. A scoped `admin` creates matching repositories.
- `ledge access list | grant <role> <subject> --scope <glob> | revoke <id>`, `/api/v1/access`, `whoami` shows roles, `LEDGE_DEFAULT_ROLE` (chart `auth.defaultRole`).
- **Tests:** every route × six callers, and a guard that fails when a route in `api.rs` has no row (it caught `/repos` during development). A mutation test (one check removed) confirmed the matrix catches it.
- **Web UI:** shows only readable repositories; sessions re-check the principal on every request.

**Storage protection ([securing-storage.md](securing-storage.md), #82)**
- AWS checklist and policies: deny-all-but-ledge bucket policy, ledge-only KMS key, SCP, IRSA trust, versioning and lifecycle, cross-account replication, a Terraform sketch.
- Found: **ledge has no Azure support** (#81, P1, v0.1). The Azure setup is described for when it lands.
- Object Lock is deferred to #36 for validation. Design 0004 was corrected: default retention keeps old versions of mutable keys; it doesn't block overwrites.

**CI and process**
- **Image builds (#85):** since DataFusion, builds took about 33 min and every `main` run was cancelled by the next merge, so no image was published after #18. Fix: a cargo-chef dependency layer, a `ci` cargo profile (no LTO) for PR and `main` images (tags keep `release`), and no image builds for docs-only pushes. Locally, a warm rebuild went from a full rebuild to **2m15s**.
- **ADR automation (#86):** approving a PR that changes a *Proposed* ADR marks it *Accepted (date, approver; #PR)* and updates the index; if the PR is merged first, the same commit lands on `main`. Approvers: variable `ADR_APPROVERS` (default `gfvioli`).
- **OpenAPI (#87):** `utoipa`, 39 operations, problem+json errors with the `errors.md` slugs, security schemes. A snapshot in `docs/api/openapi.json` that tests keep current. Response shapes are documented as types that real responses are tested against (`deny_unknown_fields`).

### Decisions

- **Demo:** marimo (Jupyter version in the backlog). "Approve" is a notebook button until real pull requests exist.
- **UI:**
  - server-rendered Rust, no JavaScript; Leptos/WASM (as in rivers) only if interactivity needs it;
  - **read-only** until RBAC and CSRF tokens exist;
  - the server serves it by default (`LEDGE_UI=true`).
- **SQL engine:** DataFusion. It is heavy to build but light to run, and it is the route to Delta (delta-rs is built on it) and Iceberg (iceberg-rust integrates with it). It stays behind the `sql` feature. See the comparison in the session discussion and the #16 description.
- **Storage access:** only ledge's identity talks to storage. Attribution is ledge's job, which makes **RBAC and storage protection P1**, and both are in **v0.1** (due **2027-01-31**).
- **RBAC** (ADR 0008, from Gian's answers): fixed roles; no path-level reads in v0.1; no anonymous access; pull requests after RBAC. Branch-protection patterns stay `admin`-only (otherwise a maintainer could unprotect `main`). The CLI flag is `--scope`, because `--repo` is global.
- **ADRs** are written as *Proposed* and accepted by approval (automation in #86), never by hand.
- **Images:** `main` images are built without LTO; tagged releases are fully optimised.
- **OpenAPI:** documented response types plus a deserialization test, instead of rewriting handlers to typed responses (possible later).

### Open questions for Gian

- ~~RBAC questions~~: answered (ADR 0008).
- ~~Backlog tracking~~: decided. GitHub Issues, milestones and the planning board; `status.md` keeps the narrative.
- Still open: org and going public (#24), publishing and first version (#25), presigned URLs (#26), legal review (#69). Is v0.1 too full for 2027-01-31? (26+ issues, including Azure #81.)

## Session 3 (2026-12-18/19, overnight and morning)

The repository moved to the **`guarapiche-labs`** org (#113). The old personal account's Actions minutes had run out, so the `main` Kubernetes runs of 2026-12-18 never started (a billing error, not a code failure). Gian asked for an issue about CI minutes (#114) and for the backlog to be worked through overnight. He reviewed and merged in the morning.

### PRs: all merged

| PR | What | Issue |
| --- | --- | --- |
| #111 | Signed commits (ADR 0009); Gian's review comments answered (no private-key blocks in the source, the `pem` crate, trusted keys public-only) | #31 |
| #112 | Record-integrity MACs on principals and role bindings | #31 |
| #113 | Org move | |
| #115 | CI: two jobs instead of six, docs-only skip, publish reuses the e2e layers | #114 |
| #116 | Path history: `log -- path` (design 0008) | #102 |
| #117 | Row-level diffs in CLI and Python, crate `ledge-rs-tables` (design 0009); the wheel grows 4.8 → 9.9 MB gz, accepted | #101 |
| #119 | `ledge://` fsspec filesystem (design 0010) | #99 |
| #120 | Client errors no longer repeat their wording | #80 |
| #121, #140 | UI layout v1: proposal, then **accepted as proposed** | #97 |
| #122 | Docker: `rust-toolchain.toml` out of the build context (arm64 publish) | |
| #123, #141 | Dependabot, now **weekly**, one grouped PR per ecosystem (majors included); `rand` 0.10, `ulid` 3, `similar` 3 | #62 |
| #124 | Chart: workload identity; CronJobs on an unfederated ServiceAccount | #34 |
| #125 | Design 0011: zero-copy import (draft, questions open) | #100 |
| #126 | Ranged reads: `ByteRange`, HTTP `Range`, Python `get(start, end)` | #118 |
| #127 | Design 0012: audit log (draft, questions open) | #31, #108 |
| #128 | Backup and restore guide | #64 |
| #130 | Chart: ServiceMonitor, PrometheusRule, Grafana dashboard | #60 |
| #131 | Status for the night | |
| #132 | CI: `e2e` cargo profile for PR images, plus separate cache scopes (only ~6% faster on the runner) | #114 |
| #133 | Design 0013: `ledge login` (draft, questions open) | #44 |
| #134 | TCP_NODELAY: small responses stalled ~40 ms | |
| #136 | Load generator and first local numbers | #63 |

**Open:** #142, Dependabot's first weekly Cargo group (`getrandom` 0.4, `maud`, `rsa`). Gian keeps it open; verify it locally before merging, since majors are included.

### Findings

- **The first image is published.** The `main` run on `7f0a6ba` (after #141) passed e2e and published amd64+arm64 to `ghcr.io/guarapiche-labs/ledge-rs`. Before that, the publish was being cancelled (#110), then the old account had no minutes, then arm64 failed on a second toolchain (#122).
- **CI minutes:** about 63% went to `k8s.yml`. A cache-missing e2e spends 17–28 min in `cargo chef cook`. #115 and #132 took the cheap wins. The open ideas in #114: nightly e2e, reusing `main`'s image on chart-only PRs, and a dependency base image keyed by the chef recipe. That last one was discussed with Gian but not decided: it costs registry storage while the repository is private.
- **Load test (local, #136):** a 40 ms Nagle stall (fixed in #134); writes bound by the store; many concurrent merges into one branch reach a p99 of 11 s, with some 503s (#135). A per-branch lock experiment is on branch `exp/branch-locks`: p99 ÷4–6, but about 25% less throughput, so not merged (details in #135).
- **Polars 2** reads custom fsspec protocols only through file objects (#119).
- **Unanswered review comments:** Gian's comments on #111 from 2026-12-18 had gone unanswered across the context restart. **At the start of every session, check every open PR for review comments** (including the inline ones).

### New issues

#114 CI minutes, #118 ranged reads (the fsspec part remains), #129 OpenTelemetry traces, #135 merge contention.

### Process changes (agreed with Gian)

- **Signed commits are required on `main`** (ruleset `required_signatures`). The agent signs with an SSH key: `~/.ssh/ledge_agent_signing`, registered on Gian's account as a *Signing key*, configured repo-locally (`gpg.format=ssh`, `commit.gpgsign=true`, `gpg.ssh.allowedSignersFile=~/.ssh/allowed_signers`). Unsigned commits block merging (`mergeStateStatus: BLOCKED`). Check with `git log --format=%G?` (`G` = good).
- **Gian merges.** After he merges, the agent rebases (with signing) only the PRs that went into conflict, and pushes each once.
- **CI runs normally.** During the morning merge sequence of session 3, the agent cancelled the runs its rebase pushes triggered (Gian had already seen those PRs pass). That was a one-off; **don't cancel workflows**. Let every run finish.
- **Dependabot:** weekly, one grouped PR per ecosystem. If it opens several anyway, replace them with one PR of our own and close theirs.

### Waiting for Gian

- **#114:** nightly e2e instead of per `main` push; a dependency base image (costs registry storage while private); going public (#24) makes standard runners free.
- **#125, #127, #133:** the open questions in designs 0011 (import), 0012 (audit log) and 0013 (`ledge login`). The drafts are merged; implementation waits for the answers.
- **Repository settings:** Dependabot security alerts; the closed duplicate project board (#2) can be deleted.

## Next: autonomous work queue (after session 3)

**Read this section first after a context restart.** Same rules as before: one issue → one PR, from `main`, opened by the bot, not merged; commits signed (see "Process changes" above). **Start by checking open PRs for review comments.**

### How to work (summary of the rules that matter here)
1. **Start:** `git checkout main && git pull`, then a new branch per item. **No stacked PRs.**
2. **Claim the issue:** assign it to `gfvioli` (bot), comment, and run `scripts/board.py status N "In progress"` (with `GH_TOKEN=$(gh-app-token)`; the org board accepts the bot).
3. **Design first** for non-trivial behavior (`docs/design/`, with Sources). Security-relevant designs wait for Gian's answers before code.
4. **Checks before every PR** (memory-safe on this 14 GB machine: always `-j 4`):
   ```sh
   cargo fmt --all && cargo clippy -j 4 --workspace --all-targets --all-features --locked -- -D warnings
   cargo test -j 4 --workspace --all-features --locked
   cargo deny check
   python3 -m unittest discover -s tools/clean-room && python3 -m unittest discover -s tools/adr && python3 tools/clean-room/wall.py scan
   uv sync --project crates/ledge-rs-py --extra demo && uv run --project crates/ledge-rs-py --no-sync pytest -q crates/ledge-rs-py/tests
   ```
   API changes: `LEDGE_UPDATE_OPENAPI=1 cargo test -p ledge-rs-server --test openapi`, then validate with `uvx --from openapi-spec-validator openapi-spec-validator docs/api/openapi.json`. Workflows: `actionlint` (download the release binary; there's no shellcheck, so pass `-shellcheck=`). Chart: run the chart job's script locally (helm and kubeconform), and use `promtool` from the `prom/prometheus` image for rules.
5. **PR:** `GH_TOKEN=$(gh-app-token) gh pr create …`, with a third-person body, absolute permalinks, "Decisions made during this PR", the clean-room attestation, and `Closes #n`. Use quoted heredocs for commit messages and bodies.
6. **Don't merge, don't change `tools/clean-room/`, don't spend money, don't publish packages.**
7. **Signed commits:** `git log --format=%G? origin/main..HEAD` must show only `G` before pushing.

### The queue
| # | Issue | What | Notes |
| --- | --- | --- | --- |
| 0 | — | Check open PRs for review comments; keep #142 (Dependabot) verified | Every session |
| 1 | **#97** step 2 | Implement layout v1 in five PRs: the frame, files and file view, Compare, SQL, overview (design 0003) | **Unblocked**: accepted as proposed |
| 2 | **#118** (rest) | fsspec `LedgeFile._fetch_range` uses `get(start, end)` with fsspec's readahead cache | Small; both halves are merged |
| 3 | **#135** | Merge contention: lock only the publish step, or batch queued merges | Design note first; numbers from the load generator |
| 4 | **#100**, **#31** (audit), **#108**, **#44** | Implement designs 0011, 0012 (then fsck history rewrites), 0013 | After Gian answers the questions in those notes |
| 5 | **#55** | `object_store::ObjectStore` over a branch (delta-rs, DataFusion in-process) | Design note: conditional puts (`PutMode::Create`) aren't atomic on a branch yet |
| 6 | **#39**, **#37**, **#38** | Staging compaction, node GC, retention | Core; design notes first; stress tests |
| 7 | **#129** | OpenTelemetry traces | `cargo deny` for the OTel crates |
| 8 | **#45** | Rate and body-size limits per principal | Tower layers; metrics; problem+json |

**Not for the agent:** #23, #58, #61, #70, #20 (kept for Mack), the decision issues (#24, #25, #26, #69), #36 Object Lock (retention semantics), #104 (needs a real Azure account, which costs money), AWS load-test numbers (cost), and the v0.1 scope review.

### Ideas beyond the queue (for Gian to prioritise; file as issues when agreed)
- **Python data helpers:** `repo.read_table(ref, path)` / `write_table(branch, path, df)` returning Arrow/Polars/pandas, so notebooks don't handle bytes.
- **Branch-per-run helper** for pipelines: `with catalog.run("silver", name=...) as branch:` creates a branch, commits on success and merges (or leaves it for review) on exit; the core of the Dagster/rivers IO managers (#59).
- **Pull requests** (#43) right after RBAC 4 (#30): stored review state, approvals by `maintainer`, merge from the UI.
- **Pre-merge checks** (#46): data-quality hooks (row counts, schema compatibility, Great Expectations / Pandera) that block a merge; pairs with pull requests.
- **Schema diff and schema-change guard** for Parquet/CSV/Delta on merge (part of #48 and #56).
- **Delta Lake time travel in the UI and SQL** (#56): register a `_delta_log` folder as a Delta table via delta-rs (DataFusion-native), query `VERSION AS OF` on any branch.
- **Retention + node GC** (#37, #38) with a cost report ("this branch keeps N GB alive").
- **Observability pack** (#60) and a **load test** (#63) with published numbers before going public.
- **Docs site** (#71) from `docs/` with the quickstart as the landing page.

## 4. Backlog and roadmap: GitHub

Everything planned is an issue. Useful views:

- **Next up:** [P1 issues](https://github.com/guarapiche-labs/ledge-rs/issues?q=is%3Aopen+label%3AP1), and [open decisions](https://github.com/guarapiche-labs/ledge-rs/issues?q=is%3Aopen+label%3Adecision) for Gian.
- **Free to pick up:** [unassigned](https://github.com/guarapiche-labs/ledge-rs/issues?q=is%3Aopen+no%3Aassignee+-label%3Adecision+-label%3Aepic), [good first issues](https://github.com/guarapiche-labs/ledge-rs/issues?q=is%3Aopen+label%3A%22good+first+issue%22).
- **Epics:** [#72 RBAC](https://github.com/guarapiche-labs/ledge-rs/issues/72), [#73 storage protection](https://github.com/guarapiche-labs/ledge-rs/issues/73), [#74 web UI follow-ups](https://github.com/guarapiche-labs/ledge-rs/issues/74).

**Roadmap = milestones** ([all](https://github.com/guarapiche-labs/ledge-rs/milestones)):

| Milestone | Theme | Highlights |
| --- | --- | --- |
| [v0.1 public](https://github.com/guarapiche-labs/ledge-rs/milestone/1) (due **2027-01-31**) | Ship it, securely | **RBAC #72** (done: #27, #28; next: #29–#31) and **storage protection #73** (done: #33; next: #34–#36, #64, signing #31), **Azure #81**, OpenAPI #19 (in review), CI #83/#84 (in review), OIDC in k8s #20, release process #21, org/public #24, publishing #25, legal review #69, onboard Mack #68 |
| [v0.2 real-world data](https://github.com/guarapiche-labs/ledge-rs/milestone/2) | Scale | presigned reads #42, compaction #39, retention and node GC #37 #38, pull requests #43, `ledge login` #44, observability #60, UI follow-ups #74 |
| [v0.3 ecosystem](https://github.com/guarapiche-labs/ledge-rs/milestone/3) | Plug into tools | S3 gateway #53, `object_store` adapter #55, async Python #57, load test #63 |
| [v0.4+ compatibility and UX](https://github.com/guarapiche-labs/ledge-rs/milestone/4) | Compatibility | lakeFS REST subset #54, hooks #46, Delta/Iceberg #56, finer RBAC scopes #32 |

The session-1 plan items are now issues: (a) OpenAPI #19, (b) OIDC in Kubernetes #20, (c) release process #21. The session-1 open questions are decision issues: org and going public #24; publishing, first version and names #25; presigned URLs #26. The fifth question ("S3 gateway or RBAC first?") was answered in session 2: RBAC first (P1).

**Decided 2026-12-18:** RBAC and storage protection are part of **v0.1**: the first public release ships with access control and a storage-protection story. Branch- and path-level scopes (#32) stay in v0.4+.

**Next:** see "Next: autonomous work queue" above.

**Project board:** [ledge-rs planning](https://github.com/users/gfvioli/projects/1) (private; views Backlog, Board, Current iteration, Roadmap, My items). Conventions:
- **Labels are the source of truth.** The board's *Priority* (P1/P2/P3) and *Size* (S/M/L) fields mirror the `P*` and `size: *` labels. *Target date* mirrors the milestone due date (v0.1: **2027-01-31**).
- **Epics use GitHub sub-issues** (#72 RBAC, #73 storage protection, #74 UI follow-ups), so the board shows *Parent issue* and *Sub-issues progress*. A sub-issue has one parent: #31 sits under #73 and #30 under #72, with cross-links in the epic bodies.
- **Automation:** the project's workflows auto-add the repo's issues and PRs, set Status on close and merge, and add sub-issues.
- **Agents:** the bot (GitHub App) can't access personal-account Projects. Board fields are set with Gian's `gh` login (`project` scope), only for board metadata; PRs, issues and labels stay with the bot. When starting an issue: assign it and set *In progress*. When filing one: set Priority, Size and Target date to match.
