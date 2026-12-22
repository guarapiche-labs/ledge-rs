# Project status and roadmap

**Start here**, then read [AGENTS.md](../AGENTS.md) (standing operational rules) and [CLEAN_ROOM.md](../CLEAN_ROOM.md) (clean-room policy).
Active architectural remediation tracker: [architecture-review-2026-12.md](architecture-review-2026-12.md) and [architecture-review-2026-12-21.md](architecture-review-2026-12-21.md). Historical session logs: [docs/sessions/](sessions/README.md).

---

## 1. Current State (`main`)

`ledge-rs` is a clean-room, permissively licensed (`MIT OR Apache-2.0`) Rust implementation of Git-style version control for data lakes—deployed as a stateless Kubernetes service with Rust, Python, CLI, and Web UI surfaces, with all metadata and data stored directly in object storage via conditional writes.

| Area | State on `main` | Reference |
| --- | --- | --- |
| Core engine | History-independent Prolly trees, branches, tags, 4-step validated staging, commit with rebase-on-conflict, `commit_changes` (batch), diff, 3-way merge (`fail`/`source-wins`/`dest-wins`), ref expressions (`~N`, `^N`, prefixes), `reset` / `reset --hard` / `revert`, author vs committer, branch protection, streaming & ranged I/O (also on the `Repo` trait), one byte-bounded `moka` cache for nodes and commits shared across the catalog, audit events for every ref move (`RefObserver`, explicit request context), zero-copy `cp`/`mv`/`rm -r`/`list_dir`, path history, Ed25519 commit signing, `fsck`, GC (data + dead tokens). **Storage format `FORMAT = 1` frozen**, guarded by a golden repository fixture | `crates/ledge-rs-core`; [design 0001](design/0001-core-data-model.md), [0006](design/0006-filesystem-operations.md)–[0008](design/0008-path-history.md), [ADR 0004](adr/0004-metadata-in-object-storage.md), [ADR 0009](adr/0009-signed-commits.md), [ADR 0010](adr/0010-storage-format-v1.md) |
| Object stores | AWS S3 & S3-compatible (RustFS), Azure Blob / ADLS Gen2 (`az://`, verified on Azurite), single-host `LocalStore` (flock CAS), `InMemory` | `location::parse`, [ADR 0005](adr/0005-test-object-store.md) |
| HTTP service | Stateless `ledge-server` (`/api/v1`), Git-vocabulary REST, RFC 9457 `problem+json` errors, HTTP `Range` (206/416), OIDC (including group claims and in-cluster Kubernetes service-account tokens) + service principals (Argon2id keys), 4-role RBAC (`reader`/`writer`/`maintainer`/`admin`), BLAKE3 record-integrity MACs, dual-sink audit log (`ledge::audit` JSON lines + MAC-chained `_ledge/audit/` batches & replica manifest, `GET /api/v1/audit`, `ledge audit verify`), OpenAPI 3.1 (`/api/v1/openapi.json`), Prometheus `/metrics`, `/healthz` & `/readyz` | `crates/ledge-rs-server`; [design 0002](design/0002-service.md), [ADR 0008](adr/0008-rbac-roles-and-scopes.md), [design 0012](design/0012-audit-log.md), [errors.md](errors.md), [openapi.json](api/openapi.json) |
| Clients & tables | Unified `Repo` trait (embedded `Repository` + HTTP `ledge-rs-client`); CLI `ledge`; Arrow multiset row diffs (`ledge-rs-tables`); Python `ledgers` (`Repository`, `Catalog`, `diff_rows`, `ledge://` `fsspec` filesystem with ranged reads pinned to a commit) and marimo demo. Quick starts in each package's README, executed in CI | `crates/ledge-rs-{client,cli,tables,py}`; [design 0009](design/0009-row-diffs.md), [0010](design/0010-fsspec.md), `examples/python/demo.py`, [Python](../crates/ledge-rs-py/README.md), [Rust client](../crates/ledge-rs-client/README.md) |
| Web UI | Server-rendered HTML (`maud`, no JS), read-only browse, unified text & Arrow row diffs, file version history, bounded read-only DataFusion SQL (`sql` feature), streamed downloads. **Layout v1 shipped** (#97): app bar with repository and ref switchers and a go-to box; tabs (Overview with ahead/behind, Files with a directory tree, Commits, Compare as a split view, SQL Studio with tables and columns); the file view is an editable query | `crates/ledge-rs-ui`; [design 0003](design/0003-web-ui.md) |
| Packaging & ops | Multi-arch distroless image `ghcr.io/guarapiche-labs/ledge-rs` (amd64+arm64, SBOM, SLSA provenance), Helm chart `deploy/helm/ledge` (IRSA/Azure Workload Identity, `ServiceMonitor`, `PrometheusRule`, Grafana dashboard, `gc` & `fsck` CronJobs, `values.schema.json`, Artifact Hub metadata), `kind` e2e in CI (including OIDC with service-account tokens). Release pipeline (release-please, crates.io and PyPI trusted publishing) ready and **dormant until public**. CodeQL, secret scanning and push protection on (Enterprise plan) | [deploying.md](deploying.md), [securing-storage.md](securing-storage.md), [backup-restore.md](backup-restore.md), [releasing.md](releasing.md), [verifying-releases.md](verifying-releases.md), [going-public.md](going-public.md) |
| Clean-room wall | Fail-closed engine (`tools/clean-room/wall.py`) enforced across pi, Claude Code, Antigravity, git pre-commit, and CI | [CLEAN_ROOM.md](../CLEAN_ROOM.md), [ADR 0002](adr/0002-clean-room-wall.md) |

---

## 2. Key Architectural Decisions

Full index and 3-tier revision rules: **[docs/adr/README.md](adr/README.md)** ([0001 license](adr/0001-dual-license.md) · [0002 clean-room](adr/0002-clean-room-wall.md) · [0003 naming](adr/0003-naming.md) · [0004 metadata in object storage](adr/0004-metadata-in-object-storage.md) · [0005 RustFS](adr/0005-test-object-store.md) · [0006 CDLA certs](adr/0006-cdla-permissive-root-certs.md) · [0007 rsa JWT verification](adr/0007-rsa-advisory-for-jwt-verification.md) · [0008 RBAC](adr/0008-rbac-roles-and-scopes.md) · [0009 signed commits](adr/0009-signed-commits.md) · [0010 storage format v1](adr/0010-storage-format-v1.md)).

- **Single storage identity:** Only `ledge`'s workload identity accesses object storage; user/pipeline authorization (RBAC) and tamper-evident attribution (signed commits, record MACs, audit log) are enforced by `ledge` ([design 0004](design/0004-storage-protection.md)).
- **Clean-branch merges & default branch protection:** Merges require a clean destination branch; `main` is protected by default (merges only, requiring `maintainer`).
- **Read-only Web UI in `v0.1`:** Browser mutations and CSRF handling (#30) are deferred to `v0.2` alongside Pull Requests (#43).
- **Storage format frozen:** `FORMAT = 1` from v0.1.0 ([ADR 0010](adr/0010-storage-format-v1.md)). A failing golden-fixture test means "needs `format = 2` and an ADR", never "regenerate the fixture".
- **Audit log in the lake, no database:** both sinks are on by default; the storage sink (#153) proves that no other identity changed the lake. Reads and small-commit paths are logged, and the ≤ 5 s crash window is disclosed ([design 0012](design/0012-audit-log.md)).
- **Going public (Gian, 2026-12-20):** the repository stays in the umbrella organisation (paid Enterprise) with no collaborators until public. Nothing is published before then. The first public version is **v0.1.0**. Gian owns PyPI and reserves the names (#24, #25; [going-public.md](going-public.md)).
- **Release cadence (Gian, 2026-12-21):** the `kind` e2e runs on every push to `main` until `v0.1.0` is tagged, then nightly (#114). A read-only audit pass runs before tagging (#200). After `v0.1.0`, the refactors (#192–#195) ship in minor releases alongside genuine `v0.2` work.
- **Cost & runner discipline:** Ask before anything that incurs cloud spend. Verify locally before pushing (#114). GitHub Code Security and Secret Protection are already licensed (Enterprise), so CodeQL runs on private.

---

## 3. Roadmap & Active Backlog

The backlog lives exclusively in **[GitHub Issues](https://github.com/guarapiche-labs/ledge-rs/issues)** and the `guarapiche-labs` planning board (`scripts/board.py`):

- **Active architectural hardening & `v0.1` execution waves:** [docs/architecture-review-2026-12.md](architecture-review-2026-12.md)
- **Next up:** [P1 issues](https://github.com/guarapiche-labs/ledge-rs/issues?q=is%3Aopen+label%3AP1) · [Unassigned ready work](https://github.com/guarapiche-labs/ledge-rs/issues?q=is%3Aopen+no%3Aassignee+-label%3Adecision+-label%3Aepic) · [Open human decisions](https://github.com/guarapiche-labs/ledge-rs/issues?q=is%3Aopen+label%3Adecision)

| Milestone | Focus | Key Remaining Items |
| --- | --- | --- |
| **[v0.1 public](https://github.com/guarapiche-labs/ledge-rs/milestone/1)** (due **2027-01-31**) | Format-frozen (`FORMAT = 1`), memory/DoS-hardened public release | **In review:** the docs site with brand and versioning (#226; #71, #229). **Remaining:** client token-file caching (#220), then the pre-release audit (#200). Findings: [architecture-review-2026-12-21.md](architecture-review-2026-12-21.md), [craftsmanship-audit-2026-12-21.md](craftsmanship-audit-2026-12-21.md). **Gian:** legal review (#69), name reservation (#25), [going-public checklist](going-public.md); Mack's onboarding (#68) after going public. Done in sessions 5–8: #97 (#212), #45 (#219, #222–#224), #150 (#218), #213 (#214), #216 (#217), #204, #221, #227, #187 (#196), #188 (#197), #189 (#198), #190 (#199), #202 (#203), #153 (#182), #146, #148, #118, #154, #31, #20, #21, #23, #61, #65, #70, #24 |
| **[v0.2 real-world data](https://github.com/guarapiche-labs/ledge-rs/milestone/2)** | Scale, governance & zero-buffer analytics | Refactors alongside feature work (#192 server, #193 core, #194 UI, #195 Python, #150 CLI), per-replica audit stream heads (#191), hot-branch group merges (#135), streaming listings (#149), `ObjectStore` branch adapter & ranged Parquet SQL (#55, #51), presigned URLs (#42), zero-copy import (#100), `fsck` history-rewrite detection (#108), Object Lock (#36), staging compaction & node/history GC (#37–#39), UI writes & PRs (#30, #43), `ledge login` (#44) |
| **[v0.3 ecosystem](https://github.com/guarapiche-labs/ledge-rs/milestone/3)** | External ecosystem & capacity | S3 gateway (#53), async Python `ledgers.aio` (#57), Dagster & rivers integrations (#59), published cloud load test (#63), docs site (#71) |
| **[v0.4+ compatibility and UX](https://github.com/guarapiche-labs/ledge-rs/milestone/4)** | Lakehouse & compatibility | lakeFS REST subset (#54), Delta/Iceberg awareness (#56), pre-merge hooks (#46), branch/path RBAC scopes (#32), advanced merge & zstd nodes (#40, #41) |
