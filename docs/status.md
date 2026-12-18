# Project status and plan

**Read this first** when starting a new session, then [AGENTS.md](../AGENTS.md) and [CLEAN_ROOM.md](../CLEAN_ROOM.md).
Last updated: 2026-12-18 (session 2, before a context restart). **After a restart, go straight to "Next: autonomous work queue".**

**The backlog lives in [GitHub Issues](https://github.com/guarapiche-labs/ledge-rs/issues)** (labels for priority, size and area; milestones for the roadmap). This file holds the narrative: state, decisions, working rules and session logs. See section 4.

## 1. Where we are

ledge-rs is a clean-room, permissively licensed (MIT OR Apache-2.0) reimplementation of Git-style version control for data lakes. It is a stateless HTTP service on Kubernetes, plus Rust and Python APIs. Orchestrator integrations (Dagster and rivers IO managers) live in **other repositories**; this repo stays small.

| Area | State | Where |
| --- | --- | --- |
| Core data model | Done, measured | [design 0001](design/0001-core-data-model.md), [findings](verification/2026-12-17-core-prototype.md) |
| Core features | branches, tags, staging, commit, `commit_changes` (batch), diff, 3-way merge (fail/source-wins/dest-wins), ref expressions (`~N`, `^N`, id prefixes), reset / reset --hard / revert, author vs committer, branch protection, streaming I/O, GC of data and staging tokens | `crates/ledge-rs-core` |
| Stores | S3 (AWS, RustFS), local directory with CAS (`LocalStore`), in-memory. **No Azure yet** (#81) | `location::parse` |
| CLI `ledge` | git-style commands, `--json`, embedded or `LEDGE_REPO=https://server/<repo>` | `crates/ledge-rs-cli` |
| Service `ledge-server` | git-style REST API, RFC 9457 errors, OIDC + service principals with access keys, **RBAC** (reader/writer/maintainer/admin per repository, `ledge access`), OpenAPI 3.1 at `/api/v1/openapi.json` (#87, in review), metrics, probes | [design 0002](design/0002-service.md), [ADR 0008](adr/0008-rbac-roles-and-scopes.md), [errors](errors.md), [openapi.json](api/openapi.json) |
| Public APIs | `Repo` trait, with an embedded and an HTTP backend; Rust `ledge-rs-client`; Python `ledgers` (`Repository` and `Catalog`: `in_memory`/`local`/`s3`/`connect`) | conformance suite: `crates/ledge-rs-client/tests/conformance.rs`; demo `examples/python/demo.py` |
| Web UI | read-only: browse, git-style and row-level diffs, file history, SQL (DataFusion); `/ui` on the server, `ledge ui` locally | [design 0003](design/0003-web-ui.md), `crates/ledge-rs-ui` |
| Security | RBAC implemented (ADR 0008); storage-protection guide for AWS ([securing-storage](securing-storage.md)); still to do: fsck #35, Object Lock #36, signed commits #31, OIDC groups #29, UI writes #30 | [0004](design/0004-storage-protection.md), [0005](design/0005-rbac.md) |
| Packaging | distroless image `ghcr.io/guarapiche-labs/ledge-rs` (amd64+arm64, SBOM, provenance), Helm chart `deploy/helm/ledge`, kind e2e in CI | [deploying](deploying.md), `.github/workflows/k8s.yml` |
| Clean-room wall | enforced for pi, Claude Code, Antigravity, git hooks and CI | [CLEAN_ROOM.md](../CLEAN_ROOM.md) |

**Milestone 1** (core + Rust/Python APIs): done, except that the demo moved to the integration repos.

**Service plan steps 1–5:** done. The OpenAPI document is in review (#87).

## 2. Decisions so far

- **ADRs:** [0001 license](adr/0001-dual-license.md) · [0002 clean-room wall](adr/0002-clean-room-wall.md) · [0003 naming](adr/0003-naming.md) (+ `import ledgers`) · [0004 metadata in object storage](adr/0004-metadata-in-object-storage.md) · [0005 RustFS](adr/0005-test-object-store.md) · [0006 CDLA root certs](adr/0006-cdla-permissive-root-certs.md) · [0007 rsa advisory](adr/0007-rsa-advisory-for-jwt-verification.md). All are Accepted.
- **Merges** only go into clean branches. **Branch protection** is on by default for `main` and configurable.
- **lakeFS** is only ever run as a black box, releases < 1.87.0, network behavior only. **No OpenAPI spec files** from lakeFS, from any source.
- **Service API:** git vocabulary as REST, not git's wire protocol.
- **Auth:** OIDC + ledge service principals with access keys. **Admin role only** (admins create identities, change settings, delete repos, run GC). General RBAC comes later.
- **Large objects:** streamed through the server in v1; presigned URLs for reads, then writes, later. *When* is undecided.
- **Cost:** stay free where possible. The one paid option under consideration is a GitHub Team org. Ask before anything that costs money.
- **GitHub org:** undecided, leaning towards a free umbrella org. Inviting Mack costs nothing on a free org.

## 3. Working rules (humans and agents)

1. **Consult before executing** a new step, or before changing tools or approach (e.g. Docker vs Podman). Propose, then wait for a go.
2. **PRs are opened by the bot** so Gian can approve them (from his phone):
   ```sh
   git push -u origin <branch>
   GH_TOKEN=$(gh-app-token) gh pr create --title "…" --body-file /tmp/pr.md   # or gh api … POST /pulls
   ```
   The token script is `~/.local/bin/gh-app-token`; its config is in `~/.config/gfvioli-piagent/` (app id 6271189, installation 194177587, private key). Never print the key or tokens. Commits stay authored and signed off (`-s`) by Gian.
3. **PR descriptions:**
   - Link everything (ADRs, design notes, findings) with **absolute permalinks to the commit SHA**. Relative links in PR bodies resolve against `/pull/` and break.
   - Write in the third person.
   - Include a "Decisions made during this PR" section when relevant.
   - Include the clean-room attestation.
4. **Avoid stacked PRs.** Prefer independent PRs against `main`. If one must be stacked, then after the base PR merges, **retarget it to `main` and rebase it onto `main` before it is merged**. Deleting the base branch first auto-closes it (#4). Merging it while it still targets the old base lands it on that branch, not `main` (#16, re-landed as #18).
5. **Merging:** Gian approves; merge with `gh pr merge --rebase --delete-branch`. Security decisions (ADRs, advisories) are never merged before approval. ADRs are written as **Proposed**; approving the PR marks them **Accepted** automatically (`.github/workflows/adr-accept.yml`, #84), so nobody edits the status by hand.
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
- CI minutes: about 2,000/month on the private repo. Each kind e2e run takes about 9–14 min.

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

## Next: autonomous work queue (session 2, after the context restart)

**Read this section first after a context restart.** Gian is away for hours and asked the agent to work through this queue on its own. Each item is one issue → one PR, opened by the bot, **not merged** (Gian approves and merges). Work top to bottom; skip an item if it's blocked, and note why in the issue.

### How to work (summary of the rules that matter here)
1. **Start:** `git checkout main && git pull`, then a new branch per item. **No stacked PRs:** branch every PR from `main`. If two items touch the same files, finish and PR the first, then do unrelated items until it's merged, or put both in one PR if they're one change.
2. **Claim the issue:** assign it to `gfvioli` (bot), comment that the agent took it, and `scripts/board.py status N "In progress"`.
3. **Design first** for non-trivial behavior (`docs/design/`, with Sources). ADRs only for decisions that need pinning; write them as *Proposed* (approval accepts them automatically, #86).
4. **Checks before every PR** (memory-safe on this 14 GB machine: always `-j 4`):
   ```sh
   cargo fmt --all && cargo clippy -j 4 --workspace --all-targets --all-features --locked -- -D warnings
   cargo test -j 4 --workspace --all-features --locked
   cargo deny check
   python3 -m unittest discover -s tools/clean-room && python3 -m unittest discover -s tools/adr && python3 tools/clean-room/wall.py scan
   uv sync --project crates/ledge-rs-py --extra demo && uv run --project crates/ledge-rs-py --no-sync pytest -q crates/ledge-rs-py/tests
   ```
   API changes: regenerate the OpenAPI snapshot (`LEDGE_UPDATE_OPENAPI=1 cargo test -p ledge-rs-server --test openapi`) and add rows to `crates/ledge-rs-server/tests/access.rs` (the route-coverage tests fail otherwise).
5. **PR:** `GH_TOKEN=$(gh-app-token) gh pr create …` with a third-person body, absolute permalinks, "Decisions made during this PR", the clean-room attestation, and `Closes #n`. **Use quoted heredocs (`<<'EOF'`) for commit messages and PR bodies:** unquoted ones run backticks as commands (that has bitten twice).
6. **New ideas and follow-ups** become issues (labels, milestone, `scripts/board.py add N P S [date]`), not edits here.
7. **Don't merge, don't change `tools/clean-room/`, don't spend money, don't publish packages.** If something needs a decision, put the question in the issue and move on.

### The queue
**Watch first:** PR #96 (e2e metrics flake). Once merged, check that the `main` Kubernetes run **publishes an image** and that #77's license-label check passes. If not, fix it first (CI history: #83, #85, #95).

| # | Issue | What | Notes |
| --- | --- | --- | --- |
| 1 | **#81** Azure storage | `az://` / `abfss://` locations via `object_store` azure; workload identity; verify conditional writes (ADR 0004) on Azurite in CI; Python `Catalog.azure`; chart values (with #34) | Biggest enterprise gap. Check the azure feature's licenses with `cargo deny`. The guide's Azure section (`securing-storage.md`, levels A/B) becomes real. |
| 2 | **#98** Filesystem operations | metadata-only copy/move, recursive delete, delimiter listing, in core, API, CLI, Python | Touches `api.rs`: do it after #81's PR is open but before other API work. |
| 3 | **#29** RBAC groups | read a configurable OIDC groups claim into `Principal.groups`; repository globs are already done | Small. Fake issuer in `tests/auth.rs`. Also keep groups in UI sessions. |
| 4 | **#35** `ledge fsck` | verify commit and node ids, data presence (optionally re-hash), report; CronJob template | Design note first (part of 0004 layer 3). |
| 5 | **#31** Signed commits, principal/policy MACs, audit log | design note first: key source (Kubernetes Secret now, KMS later), signature format inside the commit, verification in fsck and clients | Security: write an ADR (*Proposed*) for the signature scheme. Bigger item; split into PRs if needed. |
| 6 | **#97** UI layout | propose the layout first (design 0003 update with sketches), implement after Gian's feedback | Gian is unhappy mainly with the layout. Don't build the full rework before he has seen the proposal; a design PR is the deliverable here. |
| 7 | **#102** Path history in API/CLI/Python | core `history(ref, path)`; UI reuses it | Small. |
| 8 | **#101** Row diffs in CLI and Python | move the row diff out of `ledge-rs-ui`; `ledge diff --rows`; `repo.diff_rows`; demo uses it | Watch build size: keep it behind the `sql` feature. |
| 9 | **#34** Chart: workload identity values | IRSA / EKS Pod Identity / Azure WI annotations and labels | Pairs with #81. |
| 10 | **#99** fsspec filesystem | `ledge://repo/ref/path` for pandas/Polars/PyArrow/DuckDB | After #98. |
| 11 | **#80**, **#62**, **#61** | client error prefix; Renovate/Dependabot config (no paid apps); chart polish | Small fillers. Leave #23, #58, #61, #70, #20 for Mack if he's active (check assignees). |
| 12 | **#100** Zero-copy import | design note first (external addresses, GC must never delete them, checksums) | Design PR only unless time is plenty. |

**Not for this run (needs Gian):** #24 / #25 / #26 / #69 (decisions), #21 (release, needs #25), #36 Object Lock (validate after #81; costs nothing but touches retention semantics), #68 (Mack's access). And a **v0.1 scope review**: 25+ open issues for 2027-01-31; candidates to move to v0.2 are #36, #64, #58, #65. Ask, don't move.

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
