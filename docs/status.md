# Project status and plan

**Read this first** when starting a new session, then [AGENTS.md](../AGENTS.md) and [CLEAN_ROOM.md](../CLEAN_ROOM.md).
Last updated: 2026-12-18 (end of session 2).

**The backlog lives in [GitHub Issues](https://github.com/gfvioli/ledge-rs/issues)** (labels for priority, size and area; milestones for the roadmap). This file holds the narrative: state, decisions, working rules and session logs. See section 4.

## 1. Where we are

ledge-rs is a clean-room, permissively licensed (MIT OR Apache-2.0) reimplementation of Git-style version control for data lakes. It is a stateless HTTP service on Kubernetes, plus Rust and Python APIs. Orchestrator integrations (Dagster and rivers IO managers) live in **other repositories**; this repo stays small.

| Area | State | Where |
| --- | --- | --- |
| Core data model | Done, measured | [design 0001](design/0001-core-data-model.md), [findings](verification/2026-12-17-core-prototype.md) |
| Core features | branches, tags, staging, commit, `commit_changes` (batch), diff, 3-way merge (fail/source-wins/dest-wins), ref expressions (`~N`, `^N`, id prefixes), reset / reset --hard / revert, author vs committer, branch protection, streaming I/O, GC of data and staging tokens | `crates/ledge-rs-core` |
| Stores | S3 (AWS, RustFS), local directory with CAS (`LocalStore`), in-memory | `location::parse` |
| CLI `ledge` | git-style commands, `--json`, embedded or `LEDGE_REPO=https://server/<repo>` | `crates/ledge-rs-cli` |
| Service `ledge-server` | git-style REST API, RFC 9457 errors, OIDC + service principals with access keys, admin role, metrics, probes | [design 0002](design/0002-service.md), [errors](errors.md) |
| Public APIs | `Repo` trait, with an embedded and an HTTP backend; Rust `ledge-rs-client`; Python `ledgers` (`Repository` and `Catalog`: `in_memory`/`local`/`s3`/`connect`) | conformance suite: `crates/ledge-rs-client/tests/conformance.rs`; demo `examples/python/demo.py` |
| Web UI | read-only: browse, git-style and row-level diffs, file history, SQL (DataFusion); `/ui` on the server, `ledge ui` locally | [design 0003](design/0003-web-ui.md), `crates/ledge-rs-ui` |
| Security designs | storage protection and RBAC plan (drafts) | [0004](design/0004-storage-protection.md), [0005](design/0005-rbac.md) |
| Packaging | distroless image `ghcr.io/gfvioli/ledge-rs` (amd64+arm64, SBOM, provenance), Helm chart `deploy/helm/ledge`, kind e2e in CI | [deploying](deploying.md), `.github/workflows/k8s.yml` |
| Clean-room wall | enforced for pi, Claude Code, Antigravity, git hooks and CI | [CLEAN_ROOM.md](../CLEAN_ROOM.md) |

**Milestone 1** (core + Rust/Python APIs): done, except that the demo moved to the integration repos.

**Service plan steps 1–5:** done. The OpenAPI document is still pending.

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
5. **Merging:** Gian approves; merge with `gh pr merge --rebase --delete-branch`. Security decisions (ADRs, advisories) are never merged before approval.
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
| #16 (stacked on #15) | Web UI, plus a build fix | merged into `feat/catalog-demo` by mistake (stacked base); **re-landed as #18** |
| #17 | Design drafts 0004 (storage protection) and 0005 (RBAC), and the session-2 status | merged |
| #18 | #16 replayed onto `main`, unchanged | open |
| (backlog PR) | Backlog moved to GitHub Issues; issue templates; working rules 4 and 8 | open |

**Backlog migration:** 17 labels (`P1`–`P3`, `size: S/M/L`, `area: …`, `decision`, `epic`), 4 milestones (v0.1–v0.4+), 53 issues (#19–#71) and 3 epics (#72–#74).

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

### Decisions

- **Demo:** marimo (Jupyter version in the backlog). "Approve" is a notebook button until real pull requests exist.
- **UI:**
  - server-rendered Rust, no JavaScript; Leptos/WASM (as in rivers) only if interactivity needs it;
  - **read-only** until RBAC and CSRF tokens exist;
  - the server serves it by default (`LEDGE_UI=true`).
- **SQL engine:** DataFusion. It is heavy to build but light to run, and it is the route to Delta (delta-rs is built on it) and Iceberg (iceberg-rust integrates with it). It stays behind the `sql` feature. See the comparison in the session discussion and the #16 description.
- **Storage access:** only ledge's identity talks to storage. Attribution is ledge's job, which makes **RBAC and storage protection P1**.

### Open questions for Gian

- The four RBAC questions at the end of [0005](design/0005-rbac.md), now issue #27.
- ~~Backlog tracking~~: decided. GitHub Issues + milestones (a Project board is pending, see section 4); `status.md` keeps the narrative.

## 4. Backlog and roadmap: GitHub

Everything planned is an issue. Useful views:

- **Next up:** [P1 issues](https://github.com/gfvioli/ledge-rs/issues?q=is%3Aopen+label%3AP1), and [open decisions](https://github.com/gfvioli/ledge-rs/issues?q=is%3Aopen+label%3Adecision) for Gian.
- **Free to pick up:** [unassigned](https://github.com/gfvioli/ledge-rs/issues?q=is%3Aopen+no%3Aassignee+-label%3Adecision+-label%3Aepic), [good first issues](https://github.com/gfvioli/ledge-rs/issues?q=is%3Aopen+label%3A%22good+first+issue%22).
- **Epics:** [#72 RBAC](https://github.com/gfvioli/ledge-rs/issues/72), [#73 storage protection](https://github.com/gfvioli/ledge-rs/issues/73), [#74 web UI follow-ups](https://github.com/gfvioli/ledge-rs/issues/74).

**Roadmap = milestones** ([all](https://github.com/gfvioli/ledge-rs/milestones)):

| Milestone | Theme | Highlights |
| --- | --- | --- |
| [v0.1 public](https://github.com/gfvioli/ledge-rs/milestone/1) (due **2027-01-31**) | Ship it, securely | **RBAC #72** (steps #27–#31) and **storage protection #73** (#33–#36, #64, signing #31), OpenAPI #19, OIDC in k8s #20, release process #21, org/public #24, publishing #25, legal review #69, onboard Mack #68 |
| [v0.2 real-world data](https://github.com/gfvioli/ledge-rs/milestone/2) | Scale | presigned reads #42, compaction #39, retention and node GC #37 #38, pull requests #43, `ledge login` #44, observability #60, UI follow-ups #74 |
| [v0.3 ecosystem](https://github.com/gfvioli/ledge-rs/milestone/3) | Plug into tools | S3 gateway #53, `object_store` adapter #55, async Python #57, load test #63 |
| [v0.4+ compatibility and UX](https://github.com/gfvioli/ledge-rs/milestone/4) | Compatibility | lakeFS REST subset #54, hooks #46, Delta/Iceberg #56, finer RBAC scopes #32 |

The session-1 plan items are now issues: (a) OpenAPI #19, (b) OIDC in Kubernetes #20, (c) release process #21. The session-1 open questions are decision issues: org and going public #24; publishing, first version and names #25; presigned URLs #26. The fifth question ("S3 gateway or RBAC first?") was answered in session 2: RBAC first (P1).

**Decided 2026-12-18:** RBAC and storage protection are part of **v0.1**: the first public release ships with access control and a storage-protection story. Branch- and path-level scopes (#32) stay in v0.4+.

**Next session (suggested):** the decision issues (#24, #25, #27), then RBAC 1 → 2 (#27, #28) and the storage guide #33.

**Project board:** [ledge-rs planning](https://github.com/users/gfvioli/projects/1) (private; views Backlog, Board, Current iteration, Roadmap, My items). Conventions:
- **Labels are the source of truth.** The board's *Priority* (P1/P2/P3) and *Size* (S/M/L) fields mirror the `P*` and `size: *` labels. *Target date* mirrors the milestone due date (v0.1: **2027-01-31**).
- **Epics use GitHub sub-issues** (#72 RBAC, #73 storage protection, #74 UI follow-ups), so the board shows *Parent issue* and *Sub-issues progress*. A sub-issue has one parent: #31 sits under #73 and #30 under #72, with cross-links in the epic bodies.
- **Automation:** the project's workflows auto-add the repo's issues and PRs, set Status on close and merge, and add sub-issues.
- **Agents:** the bot (GitHub App) can't access personal-account Projects. Board fields are set with Gian's `gh` login (`project` scope) and only for board metadata; PRs, issues and labels stay with the bot. After labelling new issues, sync their board fields the same way.
