# Project status and plan

**Read this first** when starting a new session, then [AGENTS.md](../AGENTS.md) and [CLEAN_ROOM.md](../CLEAN_ROOM.md).
Last updated: 2026-12-18 (session 2). See "Session 2" below for what changed.

## 1. Where we are

ledge-rs is a clean-room, permissively licensed (MIT OR Apache-2.0) reimplementation of Git-style version control for data lakes. It is a stateless HTTP service on Kubernetes, plus Rust and Python APIs. Orchestrator integrations (Dagster and rivers IO managers) live in **other repositories**; this repo stays small.

| Area | State | Where |
| --- | --- | --- |
| Core data model | Done, measured | [design 0001](design/0001-core-data-model.md), [findings](verification/2026-12-17-core-prototype.md) |
| Core features | branches, tags, staging, commit, `commit_changes` (batch), diff, 3-way merge (fail/source-wins/dest-wins), ref expressions (`~N`, `^N`, id prefixes), reset / reset --hard / revert, author vs committer, branch protection, streaming I/O, GC of data and staging tokens | `crates/ledge-rs-core` |
| Stores | S3 (AWS, RustFS), local directory with CAS (`LocalStore`), in-memory | `location::parse` |
| CLI `ledge` | git-style commands, `--json`, embedded or `LEDGE_REPO=https://server/<repo>` | `crates/ledge-rs-cli` |
| Service `ledge-server` | git-style REST API, RFC 9457 errors, OIDC + service principals with access keys, admin role, metrics, probes | [design 0002](design/0002-service.md), [errors](errors.md) |
| Public APIs | `Repo` trait, with an embedded and an HTTP backend; Rust `ledge-rs-client`; Python `ledgers` (`in_memory`/`local`/`s3`/`connect`) | conformance suite: `crates/ledge-rs-client/tests/conformance.rs` |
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
4. **Stacked PRs:** after merging a base PR, **retarget the next PR to `main` before deleting the base branch**. Deleting first auto-closes it (that happened to #4).
5. **Merging:** Gian approves; merge with `gh pr merge --rebase --delete-branch`. Security decisions (ADRs, advisories) are never merged before approval.
6. **Verify locally before spending CI minutes.** Rust: `cargo fmt/clippy/test`, `cargo deny`. Containers: Podman. Chart: `helm lint` + kubeconform. Kind can't run locally (rootless Podman would need `Delegate=yes`, which requires sudo).
7. **Test discipline:** reproduce a bug in a test before fixing it, and stress race tests (release and debug, many runs).

**Environment:**
- Rust stable 1.100.
- Podman rootless; Docker needs Gian to log in again (docker group).
- For a local S3: the RustFS static binary (`gh release download 1.0.7 -R rustfs/rustfs`).
- CI minutes: about 2,000/month on the private repo. Each kind e2e run takes about 9–14 min.

## Session 2 (2026-12-18)

Gian reprioritised at the start: **web UI and a Python demo first**, then **storage protection** and an **RBAC plan**. Items (a)–(c) in section 4 moved back.

### PRs

| PR | What | State |
| --- | --- | --- |
| #15 | Multi-repository catalogs and the Python demo | open |
| #16 (stacked on #15) | Web UI, plus a build fix | open |
| #17 (this PR) | Design drafts 0004 (storage protection) and 0005 (RBAC), and this status update | open |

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

- The four RBAC questions at the end of [0005](design/0005-rbac.md).
- Backlog tracking: keep it in this file, or move actionable items to GitHub Issues + a Project?

## 4. Planned items (from session 1, now after RBAC/storage work)

Do them in this order. Each is one PR, opened by the bot.

### (a) OpenAPI document, generated from code
- **Why:** a stable, published contract for the HTTP API; client generation for other languages; the base for docs.
- **How:**
  - `utoipa` (MIT/Apache) annotations on all ~35 handlers and the request/response types;
  - serve `GET /api/v1/openapi.json`, unauthenticated, like the probes;
  - commit a snapshot `docs/api/openapi.json`;
  - a CI check fails if the generated spec differs from the snapshot, so API changes are always visible in PRs.
- **Done when:**
  - the spec validates (e.g. `openapi-spec-validator` in CI);
  - every route in `api.rs` appears in it;
  - error responses reference the problem+json schema with the slugs from [errors.md](errors.md).
- **Clean-room note:** the wall blocks `swagger.*` files and lakeFS-adjacent `openapi.*`. Our file is `openapi.json` in our own tree, which is allowed, and the scan must stay clean.

### (b) OIDC login tested inside Kubernetes
- **Why:** only access keys are e2e-tested in a cluster today. OIDC is tested in-process with a fake issuer.
- **How:**
  - in the kind e2e test, use the cluster's own service-account issuer: a pod with a projected token (`audience: ledge`) calls ledge-server, and ledge-server trusts the cluster issuer;
  - work through the issuer details:
    - issuer URL `https://kubernetes.default.svc.cluster.local`;
    - the JWKS endpoint needs either a `system:service-account-issuer-discovery` binding for unauthenticated users or an authenticated fetch;
    - TLS uses the cluster CA (`/var/run/secrets/kubernetes.io/serviceaccount/ca.crt`).
- **Likely code changes:** optional custom CA and an optional bearer token for discovery/JWKS fetches in `oidc.rs`, plus chart values for them. Document the setup in `docs/deploying.md`.
- **Done when:** the e2e test shows a pod authenticating with its projected token, the committer is `system:serviceaccount:<ns>:<sa>` (or the configured claim), and a token with the wrong audience is rejected.

### (c) Release process
- **Why:** versioned artifacts people can depend on.
- **How:**
  - Conventional Commits are already used, so `release-please` (Apache-2.0, GitHub-native) can open a release PR that bumps versions and writes `CHANGELOG.md`. Merging it tags `vX.Y.Z`.
  - On the tag:
    - the image is published as `:X.Y.Z` (already wired);
    - the chart goes to `oci://ghcr.io/gfvioli/charts` (already wired);
    - **crates.io** via **trusted publishing** (OIDC, no stored token);
    - **PyPI wheels** (`ledge-rs`) via maturin-action plus **PyPI trusted publishing**, for manylinux x86_64/aarch64, macOS and Windows; abi3 means one wheel per platform.
- **Decisions needed first:**
  - the first version number (suggest `0.1.0`);
  - whether to publish to crates.io/PyPI **while the repo is private** (the packages would be public; maybe wait until the repo is public);
  - ownership of the crates.io/PyPI accounts, and Mack as co-owner;
  - reserving the names now: `ledge-rs*` on crates.io, `ledge-rs` on PyPI, and the PEP 541 request for `ledgers`.
- **Done when:** a dry run of the release workflow on a test tag builds every artifact, and the release PR flow works.

## 5. Backlog (for roadmap planning)

Grouped by theme; **P1** = next, **P2** = soon, **P3** = later. Sizes are rough (S < 1 day, M 1–3 days, L > 3 days of agent work).

**Correctness and core**
- P1 S: fix the image license label (metadata-action overrides it to `Apache-2.0`); set `org.opencontainers.image.licenses=MIT OR Apache-2.0` explicitly.
- P2 M: GC of tree nodes and commits. Needs a safe protocol: conditional delete (S3 `If-Match` on DELETE) or mark epochs; see design 0001, "Garbage collection".
- P2 M: **retention policies** (keep N days of history per branch; lakeFS-style GC rules) on top of reachability GC.
- P2 M: staging compaction (fold sealed tokens into a tree) to make staged commits with many files cheap (E7 numbers).
- P3 M: `squash` merges, `allow-empty`, cherry-pick, merge of multiple bases (criss-cross histories), rename detection.
- P3 S: node compression (zstd) and binary checksums, about −60–70% metadata size (166 B/entry today).

**Service and API**
- P1 M: OpenAPI (item a).
- P2 M: **presigned URLs** (reads first, then multipart uploads); see design 0002, "Large objects". Timing is undecided.
- **P1** M: **RBAC**, now critical because storage sees only ledge's identity; plan in [design 0005](design/0005-rbac.md).
- P1 S: storage-protection guide (`docs/securing-storage.md`), then `ledge fsck`, Object-Lock-aware writes and GC, signed commits; plan in [design 0004](design/0004-storage-protection.md).
- P2 M: **pull requests** (stored review state; approve requires the maintainer role; UI merge button).
- P2 S: `ledge login` (OIDC device flow) for humans in the CLI.
- P2 S: rate limiting / request size limits; audit log of admin actions.
- P3 M: webhooks / hooks (pre-merge checks, e.g. data quality gates), event stream of commits and merges.
- P2 S: UI follow-ups: merge-base compare, uncommitted-changes view, schema diff, pagination, OIDC browser login (auth code + PKCE); per-path "last commit" index if history walks get slow.

**Compatibility (original milestones 2–3)**
- P2 L: **S3 gateway**: read/write branches as S3 paths (`s3://repo/branch/path`) so delta-rs, Polars, DuckDB and Spark work unchanged. Driven by what delta-rs needs.
- P3 L: **lakeFS-compatible REST subset**, verified black-box against lakeFS 1.86.0 (clean-room rules apply: no spec files, network observation only).
- P3 M: Delta / Iceberg awareness (table-level diff, conflict rules smarter than whole files).

**Clients and integrations** (integrations live in other repos)
- P1 S: publish usage docs for `ledgers` and `ledge-rs-client` (README-level quick starts, typed stubs already exist).
- P2 M: async Python API (`ledgers.aio`) for async orchestrators.
- P2 S: Jupyter version of the demo notebook (marimo version exists: `examples/python/demo.py`).
- P2 S: `object_store` adapter that exposes a branch as an `ObjectStore` for Rust consumers (delta-rs in-process).
- (external) Dagster IO manager `dagster-ledge`; rivers IO handler (ask Ion where it lives).

**Operations and packaging**
- P1 S: OIDC in k8s e2e (item b).
- P1 M: release process (item c).
- P2 S: ServiceMonitor / PrometheusRule templates and a Grafana dashboard; OpenTelemetry traces.
- P2 S: chart icon, values JSON schema (`values.schema.json`), artifacthub metadata.
- P2 S: Renovate or Dependabot (free) for dependency updates; `cargo deny` stays the gate.
- P3 M: load test (k6 or a Rust bench) against RustFS/AWS, with published numbers and a capacity guide.
- P3 S: backup/restore guide (bucket versioning/replication; the metadata is just objects).

**Security**
- P2 S: secret scanning / push protection (free on public repos), CodeQL (free on public repos), SLSA provenance verification docs.
- P2 S: key rotation for service principals (expiry dates, last-used timestamps).
- P3 M: re-evaluate ADR 0007 when `rsa` ships a constant-time release, or switch to `aws-lc-rs`.

**Project and community**
- P1 S: decide on the GitHub org (free umbrella org vs Team) and **when to make the repo public**. Going public makes Actions minutes, branch protection, CodeQL and secret scanning free.
- P2 S: onboard Mack: harness check (Antigravity hooks, CLEAN_ROOM setup table), access, review rotation.
- P2 S: legal review of the clean-room rules before going public (noted since day one).
- P2 S: CONTRIBUTING polish, issue/PR templates, CODEOWNERS, Code of Conduct, SECURITY.md.
- P3 S: docs site (mdBook or GitHub Pages, free) from `docs/`.

## 6. Proposed roadmap

| When | Theme | Contents |
| --- | --- | --- |
| **Next session** | Finish the service | (a) OpenAPI, (b) OIDC in k8s, (c) release process; image label fix; client usage docs |
| **Then: "v0.1 public"** | Ship it | decide org + make public; legal review; first release `0.1.0` (image, chart, crates, wheels); SECURITY.md, templates; Renovate |
| **v0.2** | Real-world data | presigned reads; staging compaction; retention + node GC; RBAC (repo-level); `ledge login`; observability pack |
| **v0.3** | Ecosystem | S3 gateway (delta-rs / Polars / DuckDB); `object_store` adapter; async Python; load-test numbers |
| **v0.4+** | Compatibility and UX | lakeFS-compatible REST subset (black-box verified); hooks/webhooks; web UI; table-format awareness |

Integration repos (`dagster-ledge`, rivers IO handler) can start any time after v0.1, against `Repository.connect` / the `Repo` trait.

## 7. Open questions for Gian

1. Which org setup (free umbrella vs Team), and when does the repo go public?
2. Publish to crates.io/PyPI before the repo is public?
3. First version: `0.1.0`?
4. Presigned URLs: which milestone?
5. Should the S3 gateway (v0.3) or RBAC (v0.2) come first if time is short?
