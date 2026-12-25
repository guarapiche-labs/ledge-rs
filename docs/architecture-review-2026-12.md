# Architectural & Workflow Review (December 2026)

- **Date:** 2026-12-19
- **Baseline:** `main` at `7f0a6ba`
- **Follow-up Review (2026-12-21):** [architecture-review-2026-12-21.md](architecture-review-2026-12-21.md) (`AR-11`–`AR-16` and final `v0.1` Wave 5 blueprint)
- **Follow-up Review (2026-12-25):** [architecture-review-2026-12-25.md](architecture-review-2026-12-25.md) (progress on every earlier finding, `AR-17`–`AR-21`, `WF-05`–`WF-06`) and [craftsmanship-audit-2026-12-25.md](craftsmanship-audit-2026-12-25.md)
- **Purpose:** Independent architectural and workflow audit of `ledge-rs`, with a live remediation tracker and a first-principles revision of the `v0.1` milestone.

---

## 1. Live Remediation Tracker

Update the status checkboxes and PR links below as items land.

### Code & Architecture Findings

| ID | Area | Finding / Work Item | Pri | Size | Issue | Target | Status |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `AR-01` | Core, Server, Security | Replace recursive glob matching (`*` exponential backtracking CPU DoS) with one shared linear-time matcher | P1 | S | [#144](https://github.com/guarapiche-labs/ledge-rs/issues/144) | `v0.1` | - [x] Done ([#160](https://github.com/guarapiche-labs/ledge-rs/pull/160)) |
| `AR-02` | Core, Client, Security | Deserialize `Commit` canonically in `ledge-rs-client` and pin byte-for-byte signed-commit golden test vectors | P1 | S | [#145](https://github.com/guarapiche-labs/ledge-rs/issues/145) | `v0.1` | - [x] Done ([#161](https://github.com/guarapiche-labs/ledge-rs/pull/161)) |
| `AR-03` | Core, Server, UI | Add streaming byte I/O to `Repo` trait and fix unbounded full-file buffering in `/ui` `raw` downloads (pod OOM) | P1 | M | [#146](https://github.com/guarapiche-labs/ledge-rs/issues/146) | `v0.1` | - [x] Done ([#167](https://github.com/guarapiche-labs/ledge-rs/pull/167)) |
| `AR-04` | Web UI (SQL) | Extract referenced SQL tables from `sqlparser` AST instead of substring matching; surface name collisions; cap tree scan | P1 | S | [#147](https://github.com/guarapiche-labs/ledge-rs/issues/147) | `v0.1` | - [x] Done ([#162](https://github.com/guarapiche-labs/ledge-rs/pull/162)) |
| `AR-05` | Core, Server | Replace isolated per-repo `.clear()` caches with a process-wide byte-bounded LRU cache across `Catalog` | P2 | M | [#148](https://github.com/guarapiche-labs/ledge-rs/issues/148) | `v0.1` | - [x] Done ([#169](https://github.com/guarapiche-labs/ledge-rs/pull/169), `moka`) |
| `AR-06` | Core | Two-tier hot-branch merge contention fix: per-branch local FIFO queue + group-merge commit chaining into one CAS | P2 | M | [#135](https://github.com/guarapiche-labs/ledge-rs/issues/135) | `v0.2` | - [x] Done ([#334](https://github.com/guarapiche-labs/ledge-rs/pull/334), [#337](https://github.com/guarapiche-labs/ledge-rs/pull/337), [#339](https://github.com/guarapiche-labs/ledge-rs/pull/339), [#340](https://github.com/guarapiche-labs/ledge-rs/pull/340); design 0019) |
| `AR-07` | Core, Server | Stream `Store::list_meta` in `gc`/`fsck` and add paginated `Repo::list` / `Repo::diff` for 10M+ object lakes | P2 | M | [#149](https://github.com/guarapiche-labs/ledge-rs/issues/149) | `v0.2` | - [ ] Design 0023 in review ([#358](https://github.com/guarapiche-labs/ledge-rs/pull/358)) |
| `AR-08` | Core, UI, Compat | Pull `object_store::ObjectStore` branch adapter and ranged Parquet DataFusion reads forward from `v0.3` to `v0.2` | P2 | M | [#55](https://github.com/guarapiche-labs/ledge-rs/issues/55), [#51](https://github.com/guarapiche-labs/ledge-rs/issues/51) | `v0.2` | - [x] Moved to `v0.2` |
| `AR-09` | CLI | Feature-gate `ui` (DataFusion) and `tables` (Arrow/Parquet) in `ledge-rs-cli` for optional lean CLI builds | P2 | S | [#150](https://github.com/guarapiche-labs/ledge-rs/issues/150) | `v0.1` (pulled forward by Gian, 2026-12-22) | - [x] Done |
| `AR-10` | Core | Freeze `FORMAT = 1` contract ([ADR 0010](adr/0010-storage-format-v1.md)), add golden compatibility fixtures, remove prototype banner | P1 | S | [#154](https://github.com/guarapiche-labs/ledge-rs/issues/154) | `v0.1` | - [x] Done ([#157](https://github.com/guarapiche-labs/ledge-rs/pull/157), [#171](https://github.com/guarapiche-labs/ledge-rs/pull/171)) |

### Open Design Draft Refinements

| ID | Design Note | Architectural Adjustment Required Before Coding | Issue | Target | Status |
| --- | --- | --- | --- | --- | --- |
| `DR-01` | [0012 Audit log](design/0012-audit-log.md) | Pass `{request_id, principal}` explicitly on `Repository::with_identity` (do **not** use Tokio `task_local!`); anchor replica streams or tie storage sink to Object Lock | [#31](https://github.com/guarapiche-labs/ledge-rs/issues/31), [#153](https://github.com/guarapiche-labs/ledge-rs/issues/153) | `v0.1` (both sinks; Gian 2026-12-20) | - [x] Done ([#177](https://github.com/guarapiche-labs/ledge-rs/pull/177), [#182](https://github.com/guarapiche-labs/ledge-rs/pull/182)) |
| `DR-02` | [0011 Zero-copy import](design/0011-zero-copy-import.md) | Verify `object_store` versioned `GetOptions` on RustFS/Azurite first; avoid synchronous 1M-object HTTP `POST` (60 s proxy timeout) | [#100](https://github.com/guarapiche-labs/ledge-rs/issues/100) | `v0.2` | - [x] Design updated |
| `DR-03` | [0013 `ledge login`](design/0013-cli-login.md) | Document dedicated OIDC public `client_id` requirement when sharing an IdP tenant across multiple apps | [#44](https://github.com/guarapiche-labs/ledge-rs/issues/44) | `v0.2` | - [x] Design updated |

### Workflow & Process Enhancements

| ID | Area | Enhancement | Pri | Size | Issue | Target | Status |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `WF-01` | Docs, Process | Split evergreen operational rules (`AGENTS.md`), concise live snapshot (`docs/status.md`), and archived session logs (`docs/sessions/`) | P2 | S | [#151](https://github.com/guarapiche-labs/ledge-rs/issues/151) | `v0.1` | - [x] Done ([#158](https://github.com/guarapiche-labs/ledge-rs/pull/158)) |
| `WF-02` | CI, Packaging | Expand `k8s.yml` `paths-ignore` (`crates/ledge-rs-py/**`, `examples/**`, `tools/**`, `scripts/**`) and use prebuilt `cargo-chef` binary in `Dockerfile` | P1 | S | [#114](https://github.com/guarapiche-labs/ledge-rs/issues/114) | `v0.1` | - [x] Done ([#159](https://github.com/guarapiche-labs/ledge-rs/pull/159)) |
| `WF-03` | Multi-Agent | Replace 20-PR overnight bursts with conflict-free waves of 2–4 orthogonal PRs and an explicit Architect -> Builder review gate | P1 | — | Process | Immediate | - [x] Active |
| `WF-04` | ADR Governance | Sign auto-accepted ADR commits via GraphQL and adopt 3-tier ADR revision policy (`Design Note` / `Amendment` / `Supersedes`) | P1 | S | [#155](https://github.com/guarapiche-labs/ledge-rs/issues/155) | `v0.1` | - [x] Done ([#156](https://github.com/guarapiche-labs/ledge-rs/pull/156), [#157](https://github.com/guarapiche-labs/ledge-rs/pull/157)) |

---

## 2. What Is Architecturally Strong (Keep & Protect)

Before listing what to change, four foundational choices in `ledge-rs` are exceptionally well-executed and should remain non-negotiable invariants:

1. **Database-free Object-Store Native Core ([ADR 0004](adr/0004-metadata-in-object-storage.md), [design 0001](design/0001-core-data-model.md)):** Storing committed state in **history-independent Prolly trees** (`crates/ledge-rs-core/src/tree.rs`) and advancing branch heads via conditional writes (`If-Match` / `If-None-Match: *`) eliminates StatefulSets and external KV databases. Every server replica is stateless, tree equality reduces to 32-byte root hash equality, and `diff` skips shared subtrees in $O(\Delta)$.
2. **Adversarial Protocol Verification (`docs/verification/`):** Building deterministic/jittered latency injection directly into `Store` (`crates/ledge-rs-core/src/store.rs`) and proving concurrency protocols with randomized stress suites caught subtle distributed bugs early (the 4-step staging write-validation protocol, commit rebase-on-CAS-conflict, incremental GC re-marking, and the `TCP_NODELAY` Nagle stall).
3. **Outer + Inner Security Coherence ([design 0004](design/0004-storage-protection.md), [ADR 0008](adr/0008-rbac-roles-and-scopes.md), [ADR 0009](adr/0009-signed-commits.md)):** Because object storage sees only `ledge-server`'s workload identity, `ledge` treats internal attribution as a cryptographic responsibility: Ed25519 commit signatures keyed outside storage, keyed BLAKE3 MACs on `_ledge-server/` records, uncached `fsck` Merkle verification, and route-matrix-enforced RBAC.
4. **Fail-Closed Clean-Room Governance ([CLEAN_ROOM.md](../CLEAN_ROOM.md)):** Enforcing access and content rules across five harness/CI adapters alongside mandatory `Sources` tables in every design note provides verifiable provenance.

---

## 3. Detailed Architectural Critique & Remediation Specs

### `AR-01`: Exponential Wildcard Backtracking in Glob Matchers ([#144](https://github.com/guarapiche-labs/ledge-rs/issues/144))

- **Locations:** `glob_match` in `crates/ledge-rs-core/src/repo.rs` and `glob` in `crates/ledge-rs-server/src/access.rs`.
- **Problem:** Both functions evaluate `*` via naive two-branch recursion (`go(&p[1..], n) || (!n.is_empty() && go(p, &n[1..]))`). Because `validate_scope` (up to 63 chars) and `set_protected_branches` allow multiple `*` wildcards interspersed with literals, a valid pattern such as `*a*a*a*a*a*a*a*a*b` against a non-matching target causes $O(2^k)$ backtracking and blocks a Tokio worker thread.
- **Fix:** Replace both copies with one shared iterative two-pointer (`star_idx` / `match_idx`) function in `ledge-rs-core` running in $O(|p| \cdot |n|)$ worst-case time and $O(1)$ space.

### `AR-02`: Canonical `Commit` Deserialization & Signed-Commit Golden Vectors ([#145](https://github.com/guarapiche-labs/ledge-rs/issues/145))

- **Locations:** `crates/ledge-rs-core/src/signing.rs`, `crates/ledge-rs-core/src/model.rs`, `commit_from` in `crates/ledge-rs-client/src/lib.rs`.
- **Problem:** `signing::message` verifies Ed25519 commit signatures by cloning `Commit`, clearing `signature = None`, and calling `serde_json::to_vec`. Meanwhile, `ledge-rs-client`'s `commit_from` manually reconstructs `Commit` with hardcoded `format: 1`, `.unwrap_or(0)` numeric fallbacks, and `.filter(|a| *a != committer)` on `author`. Any commit stored with `author == Some(committer)` or a future format version re-serializes to different bytes on the client than the server signed. In addition, historical signature validity permanently depends on `Commit` field order and `serde_json` string-escaping rules.
- **Fix:** Normalize `author` at commit creation time in `ledge-rs-core`, deserialize `Commit` directly via `serde` in `ledge-rs-client`, and pin byte-for-byte golden signed-commit vectors before `v0.1` freezes `FORMAT = 1`.

### `AR-03`: Streaming I/O Gap in `Repo` & Web UI Download Pod OOM ([#146](https://github.com/guarapiche-labs/ledge-rs/issues/146))

- **Locations:** `crates/ledge-rs-core/src/api.rs`, `pages::raw` in `crates/ledge-rs-ui/src/pages.rs`, `crates/ledge-rs-client/src/lib.rs`, `crates/ledge-rs-cli/src/main.rs`.
- **Problem:** `Store` and `Repository` support constant-memory streaming (`get_stream`, `get_range_stream`, `put_stream`), and `/api/v1` calls `Repository` directly to stream object bodies. However, the public `Repo` trait only exposes whole-object `Bytes` methods. Consequently, every `Arc<dyn Repo>` consumer buffers full files—most critically `pages::raw` (`/ui` file download), which calls `r.get(&reference, &q.path)` with no size guard and will OOM-kill `ledge-server` when a user downloads a multi-GB file.
- **Fix:** Promote streaming byte read/write methods into `Repo` (keeping `get`/`put` as default convenience wrappers for small buffers), implement them on `RemoteRepository` via `reqwest` streams, and switch `/ui` `raw` downloads and CLI file transfers to streaming.

### `AR-04`: Web UI SQL Substring Table Loading, Name Collisions & Full-Tree Scans ([#147](https://github.com/guarapiche-labs/ledge-rs/issues/147))

- **Locations:** `run_sql` and `sql` in `crates/ledge-rs-ui/src/pages.rs`, `table_name` in `crates/ledge-rs-ui/src/sql.rs`.
- **Problem:**
  1. `run_sql` checks `lower.contains(t.as_str())` against the raw SQL string to decide which files to download into RAM. A repository containing `t.parquet`, `from.csv`, or `orders.parquet` silently downloads them whenever a user runs `SELECT * FROM orders_2025 LIMIT 20`, wasting I/O and exhausting the 256 MiB `MAX_INPUT` cap.
  2. `table_name` maps distinct paths (`a/b_c.parquet` and `a_b/c.parquet`) to `a_b_c`, silently overwriting tables.
  3. Opening `/sql` executes an unbounded `r.list(&reference, "")` across every leaf in the repository.
- **Fix:** Walk the `sqlparser` AST (already parsed in `check_read_only`) to extract real table references (excluding CTE aliases), detect/report table-name collisions explicitly, and cap initial table-catalog scans on `/sql`.

### `AR-05`: Process-Wide Bounded Cache Across `Catalog` ([#148](https://github.com/guarapiche-labs/ledge-rs/issues/148))

- **Locations:** `crates/ledge-rs-core/src/catalog.rs`, `NodeCache` in `crates/ledge-rs-core/src/tree.rs`, `Inner::commits` in `crates/ledge-rs-core/src/repo.rs`.
- **Problem:** `Catalog` caches every opened `Repository` handle forever (`Catalog::list()` opens all of them), and each `Repository` maintains an independent `256 MiB` `NodeCache` (sized by *encoded* bytes rather than the ~2–4× larger decoded heap structs) plus up to `100,000` `Commit`s, evicting via `map.clear()`. Multi-repository servers face both unbounded aggregate cache growth (10+ GB across 20 active repos) and total-cache-flush latency cliffs.
- **Fix:** Because `TreeId` and `CommitId` are globally unique 32-byte BLAKE3 digests of immutable content, share one byte-bounded, incrementally evicted (sharded LRU/TinyLFU) cache across the `Catalog`, weighted by approximate decoded memory size and exposed via server configuration and Prometheus metrics.

### `AR-06`: Hot-Branch Merge Contention ([#135](https://github.com/guarapiche-labs/ledge-rs/issues/135))

- **Locations:** `crates/ledge-rs-core/src/repo.rs`, findings in `docs/verification/2026-12-19-load-test-local.md`.
- **Problem:** Under 32–64 concurrent pipeline runs merging into `main`, optimistic CAS retries cause unfair tail latencies (11–24 s p99) and `503 concurrent-update` failures.
- **Fix:** Implement a two-tier design:
  1. **Per-branch in-process FIFO async queue** in `Repository::Inner` so concurrent merges on the same pod serialize locally without racing each other on S3 (reducing S3 CAS contenders from $N_{\text{clients}}$ to $N_{\text{replicas}}$).
  2. **Group-merge commit chaining:** When $k$ merges wait in the queue for `dest`, compute their chained merge trees and commits in memory (`c_1 -> c_2 -> ... -> c_m`), write immutable nodes/commits concurrently, and advance `_ledge/refs/branches/<dest>` in **one S3 CAS**.

### `AR-07`, `AR-08`, `AR-09`: Scale-Out Listings, DataFusion `ObjectStore` Pushdown & Lean CLI

- **Streaming object listings ([#149](https://github.com/guarapiche-labs/ledge-rs/issues/149)):** `Store::list` and `Store::list_meta` currently collect all keys into a `Vec`. Streaming them keeps `gc` and `fsck` memory bounded on 10M-object buckets; paginated `Repo::list` and `Repo::diff` do the same for large branches.
- **Pull `#55` + `#51` into `v0.2`:** Implementing `object_store::ObjectStore` over `(Arc<dyn Repo>, Ref)` (`#55`) lets DataFusion (`#51`) read Parquet footers and row groups via HTTP `Range` / `get_range` instead of loading entire files into `MemTable`, and directly unlocks in-process `delta-rs` reads.
- **Optional lean CLI ([#150](https://github.com/guarapiche-labs/ledge-rs/issues/150)):** Feature-gating `ui` and `tables` (enabled by default) in `ledge-rs-cli` allows fast, minimal ~10 MB CLI builds when embedded SQL/UI is not needed, and cleans up inconsistent direct `object_store` features in `crates/ledge-rs-cli/Cargo.toml`.

### Open Design Draft Refinements (`DR-01` – `DR-03`)

1. **[Design 0012 — Audit log](design/0012-audit-log.md) ([#31](https://github.com/guarapiche-labs/ledge-rs/issues/31)):** Do **not** use Tokio `task_local!` to pass `{request_id, principal}` into `RefObserver`—any `tokio::spawn` inside a handler or stream combinator silently drops task-locals. Pass request/audit metadata explicitly through `Repository::with_identity(...)`, which the server already constructs per request. For `v0.1`, ship the structured stdout sink (`ledge::audit`); defer the storage hash-chain sink (or anchor replica stream heads in a MAC-sealed manifest so an attacker cannot delete an entire ephemeral pod's `<replica>/` prefix) alongside Object Lock (`#36`) in `v0.2`.
2. **[Design 0011 — Zero-copy import](design/0011-zero-copy-import.md) ([#100](https://github.com/guarapiche-labs/ledge-rs/issues/100)):** Before coding, run a verification script against RustFS and Azurite for `object_store` versioned `GetOptions` / `head` version IDs. Avoid synchronous HTTP `POST` imports of 1M objects, which will trip 60 s Ingress/load-balancer timeouts; use an async job or smaller synchronous cap + job API.
3. **[Design 0013 — `ledge login`](design/0013-cli-login.md) ([#44](https://github.com/guarapiche-labs/ledge-rs/issues/44)):** Document in `deploying.md` that the CLI's public OIDC `client_id` must be dedicated to `ledge` (never shared with another application in the same IdP realm) when added to `--oidc-audience`.

---

## 4. Workflow & Multi-Agent Process Enhancements

1. **Wave-Based Execution Instead of 20-PR Overnight Bursts (`WF-03`):**
   - Opening 20+ concurrent PRs against `main` creates O(N) rebase churn on shared files (`Cargo.lock`, `deploy/helm/ledge/values.yaml`, `docs/api/openapi.json`, `docs/design/README.md`, `crates/ledge-rs-client`), re-running CI on every rebase.
   - **Rule:** Group implementation work into **orthogonal waves of 2–4 PRs** touching disjoint crates, merging foundational `ledge-rs-core` / `Repo` changes before fanning out to `client` / `cli` / `py` / `ui`.
2. **Separate Rules, Live Status, and Session Diaries ([#151](https://github.com/guarapiche-labs/ledge-rs/issues/151)):**
   - `docs/status.md` currently mixes evergreen rules, system inventory (parts of which still say *"No Azure yet"* and *"No RBAC yet"*), and long session logs.
   - **Rule:** Keep standing operational rules in `AGENTS.md`, archive session logs in `docs/sessions/`, and keep `docs/status.md` under 100 lines as an accurate snapshot of `main`.
3. **Close Remaining CI-Minute Leaks ([#114](https://github.com/guarapiche-labs/ledge-rs/issues/114)):**
   - Expand `k8s.yml` `paths-ignore` on `main` pushes to exclude `crates/ledge-rs-py/**`, `examples/**`, `tools/**`, and `scripts/**` so Python/tooling merges don't trigger 25-minute Docker + `kind` + multi-arch image builds.
   - Fetch the pinned prebuilt `cargo-chef` binary (verified by SHA256) in `Dockerfile` instead of compiling it from source with `cargo install cargo-chef`.
4. **Architect + Builder Separation of Duties:**
   - When one agent session both authors a design note and immediately codes it, structural assumptions go unchallenged. Keep an explicit **design review gate**: challenge failure modes, resource bounds (memory/CPU/round-trips), and wire/storage format invariants before implementation begins, and run independent read-only audits on security- or concurrency-sensitive PRs.

---

## 5. First-Principles Revision of `v0.1`

Rather than anchoring on the early October demo scope (`docs/scope.md`) or treating the current 20-issue `v0.1 public` list on GitHub as fixed, `v0.1` should be defined by what `ledge-rs` **already is today** and what becomes **expensive to change once public**:

### The `v0.1` Release Thesis

> **`v0.1` = Format-stable (`FORMAT = 1`), memory- and DoS-hardened stateless service + read-only Web UI + Rust/Python/CLI clients, ready for public open-source release.**

Two criteria govern what belongs in `v0.1` (target **2027-01-31**):
1. **Must land in `v0.1`:** Anything that changes `_ledge/` storage serialization or signature canonicalization (`#145`), stabilizes the core `Repo` trait (`#146`), fixes single-request pod OOMs/CPU hangs/broken queries (`#144`, `#146`, `#147`, `#148`), completes the baseline Kubernetes auth/audit story (`#20`, `#31` stdout sink), or gates going public safely (`#21`, `#23`, `#24`, `#25`, `#65`, `#69`, `#70`, `#114`).
2. **Defer to `v0.2`:** Additive capabilities that do **not** break `FORMAT = 1` and introduce new operational or security surfaces better built calmly after the public cut.

### Proposed Milestone Rebalancing

#### A. Pull INTO `v0.1` (Architectural Hardening)
- **[#144](https://github.com/guarapiche-labs/ledge-rs/issues/144)** (`P1`, `S`): Linear-time glob matcher across core and server.
- **[#145](https://github.com/guarapiche-labs/ledge-rs/issues/145)** (`P1`, `S`): Canonical `Commit` deserialization in `ledge-rs-client` + golden signed-commit vectors.
- **[#146](https://github.com/guarapiche-labs/ledge-rs/issues/146)** (`P1`, `M`): Streaming byte I/O on `Repo` + streaming `/ui` `raw` downloads.
- **[#147](https://github.com/guarapiche-labs/ledge-rs/issues/147)** (`P1`, `S`): UI SQL AST table extraction, collision detection, and bounded catalog scan.
- **[#148](https://github.com/guarapiche-labs/ledge-rs/issues/148)** (`P2`, `M`): Process-wide byte-bounded cache across `Catalog`.
- **[#151](https://github.com/guarapiche-labs/ledge-rs/issues/151)** (`P2`, `S`): Split `AGENTS.md`, concise `docs/status.md`, and session logs.

#### B. Move OUT of `v0.1` -> `v0.2` (Additive, Non-Format-Breaking)
- **[#30](https://github.com/guarapiche-labs/ledge-rs/issues/30)** (*UI writes with CSRF tokens*): Read-access filtering in the UI is already live (`#79`). Keep `/ui` **strictly read-only in `v0.1`** (zero browser mutation/CSRF surface while UI layout v1 `#97` settles) and ship UI writes alongside Pull Requests (`#43`) in `v0.2` (optionally showing the viewer's read-only role badge inside `#97`).
- **[#36](https://github.com/guarapiche-labs/ledge-rs/issues/36)** (*Object Lock per-object retention headers + retention-aware GC*): Layer-1 IAM isolation + bucket versioning (`docs/securing-storage.md`) already ships. Per-object lock headers across S3/Azure and lock-aware GC pair naturally with retention policies (`#38`) in `v0.2`.
- **[#108](https://github.com/guarapiche-labs/ledge-rs/issues/108)** (*`fsck` history-rewrite detection*): Depends on the opt-in storage audit sink (`#31` / Design 0012). Close `#31` in `v0.1` with explicit `Identity` context + the structured stdout `ledge::audit` sink, and deliver storage-chain audit replay + `#108` together in `v0.2`.
- **[#58](https://github.com/guarapiche-labs/ledge-rs/issues/58)** (*Jupyter copy of the marimo demo*): `examples/python/demo.py` already runs both interactively and in CI; maintaining a duplicate `.ipynb` before `v0.1` freezes adds churn without new coverage.
- **[#104](https://github.com/guarapiche-labs/ledge-rs/issues/104)** (*Real Azure account conditional-write verification*): Keep Azurite-verified Azure support labeled *Preview* in `v0.1` release notes unless an explicit cloud test run is approved before tag time, so paid cloud access never blocks engineering freeze.

#### C. Pull Forward from `v0.3` -> `v0.2`
- **[#55](https://github.com/guarapiche-labs/ledge-rs/issues/55)** (`object_store::ObjectStore` adapter over a ref/branch) and **[#51](https://github.com/guarapiche-labs/ledge-rs/issues/51)** (DataFusion ranged Parquet reads): Once `#146` adds streaming to `Repo`, `#55` + `#51` are small and immediately turn `/ui` SQL and Rust integrations into zero-buffer Parquet engines.

#### D. Keep in `v0.1` (Existing Release Spine)
- **Decisions & Governance:** [#24](https://github.com/guarapiche-labs/ledge-rs/issues/24) (org & going public), [#25](https://github.com/guarapiche-labs/ledge-rs/issues/25) (versioning & package publishing), [#69](https://github.com/guarapiche-labs/ledge-rs/issues/69) (legal review), [#68](https://github.com/guarapiche-labs/ledge-rs/issues/68) (Mack onboarding).
- **Security & K8s Verification:** [#20](https://github.com/guarapiche-labs/ledge-rs/issues/20) (OIDC in `kind` e2e), [#31](https://github.com/guarapiche-labs/ledge-rs/issues/31) (structured audit log with explicit `Identity` context), [#65](https://github.com/guarapiche-labs/ledge-rs/issues/65) (secret scanning, CodeQL, SLSA docs).
- **UX, Docs & Release Packaging:** [#97](https://github.com/guarapiche-labs/ledge-rs/issues/97) (accepted Web UI layout v1), [#21](https://github.com/guarapiche-labs/ledge-rs/issues/21) (release automation), [#23](https://github.com/guarapiche-labs/ledge-rs/issues/23) (Rust/Python quickstarts), [#61](https://github.com/guarapiche-labs/ledge-rs/issues/61) (Helm schema & metadata), [#70](https://github.com/guarapiche-labs/ledge-rs/issues/70) (community/security files), [#114](https://github.com/guarapiche-labs/ledge-rs/issues/114) (CI minutes).

### Recommended `v0.1` Execution Waves (Conflict-Free)

**Progress (end of session 5, 2026-12-20):** Waves 1 and 2 are done. Wave 3 is done except #97 PRs 2–5. Wave 4 is done except Gian's gates (#69 legal review, #25 name reservation). One item was added: **#153** (storage audit sink), moved into v0.1 by Gian's design 0012 decision. Remaining engineering for v0.1: **#153** and **#97 PRs 2–5**.

1. **Wave 1 — Core & Security Invariants (disjoint touches, fast PRs):** ✅
   - `#144` (shared linear-time glob matcher)
   - `#145` (canonical `Commit` client deserialization + signed-commit golden vectors)
   - `#114` / `#151` (`k8s.yml` `paths-ignore` + prebuilt `cargo-chef` + `AGENTS.md`/`status.md` split)
2. **Wave 2 — Streaming & Memory Bounds:** ✅ (#165–#169)
   - `#146` (streaming `Repo` trait + streaming `/ui` `raw` downloads + CLI streaming)
   - `#148` (process-wide byte-bounded `Catalog` cache)
   - `#118` remainder (`fsspec` ranged `_fetch_range` on top of `#119` + `#126`)
   - *(Session 5)* design 0003 change: the query lives in the file view, and the SQL tab becomes **SQL Studio** (docs only, so `#97` can start right after `#146`)
   - *(Session 5)* dependency update superseding `#142` (maud 0.28 port, `rsa` 0.10, ADR 0007 ignore removed)
3. **Wave 3 — UI & Audit Closure:** ✅ except #97 PRs 2–5 (PR 1: #170; #154: #171; #31: #177; #20: #179)
   - `#147` (UI SQL AST table extraction & collision handling) — done in Wave 1 (`#162`)
   - `#97` (Web UI layout v1, in its planned PR sequence; PR 1 waits for `#146` because both edit `pages.rs`)
   - `#154` (`FORMAT = 1` golden fixtures; core tests only)
   - `#31` (revised Design 0012: explicit `Identity` audit context + stdout `ledge::audit` sink) and `#20` (OIDC in `kind` e2e)
4. **Wave 4 — Public Launch Polish:** ✅ engineering (#172, #173, #174, #178, #180); #24 decided; #25 and #69 open with Gian.
   - `#21`, `#23`, `#61`, `#65`, `#70`, plus closing decision gates `#24`, `#25`, `#69`.
5. **Wave 5 — Close v0.1:** #153 done (#182). The [2026-12-21 review](architecture-review-2026-12-21.md) and [craftsmanship audit](craftsmanship-audit-2026-12-21.md) added `AR-11`–`AR-16`, filed in session 6:
   - **5A, one PR per crate:** ✅ #187 `AR-11` core (#196), #188 `AR-12` server (#197), #189 `AR-13` Python (#198), #190 `RC-02` UI (#199).
   - **5B (in review, session 7):** #97 PRs 2–5 as stacked PRs #205–#208 (with `AR-14`: `list_dir` for the Files tree, shared refs), #114 `AR-15` (#204), then the pre-release audit #200.
   - **Later (v0.2, alongside feature work):** #191 (`AR-16`), #192–#195 and #150 (modularity, typed responses, Python streaming and ergonomics).

   Session 5's plan for this wave:
   - `#153` storage audit sink (core and server; on by default with the integrity key; disclose the flush window)
   - `#97` PR 2 (files tree and the file view with the inline query), then PR 4 (SQL Studio), PR 3 (Compare split view) and PR 5 (Overview ahead/behind). These are sequential PRs in `ledge-rs-ui`; run them alongside `#153`, which touches other crates.

---

## Attestation

- [x] I have not read lakeFS source code (any version) while working on this review, and no lakeFS source was given to any AI tool used for it.
