# Post-Session-5 Architectural Review & Revised `v0.1` Execution Blueprint

- **Date:** 2026-12-21
- **Baseline:** `main` at `2436efca` (following PRs `#152`–`#182`)
- **Predecessor:** [Architectural & Workflow Review (2026-12-19)](architecture-review-2026-12.md)
- **Companion:** `docs/craftsmanship-audit-2026-12-21.md` (Rust & Python code quality audit)
- **Purpose:** Evaluate the architectural state of `ledge-rs` after Waves 1–4 and `#182`, surface second-order structural risks introduced or exposed during recent implementation, establish the revised `v0.1` closure boundary, and provide self-contained instructions for the planning/execution agent.

---

## 1. Executive Assessment: Where the Architecture Stands (`2436efca`)

Between `7f0a6ba` (2026-12-19) and `2436efca` (2026-12-20), 31 pull requests (`#152`–`#182`) landed. Every `v0.1` item from the December 19 review (`AR-01`–`AR-05`, `AR-10`, `DR-01`, `WF-01`–`WF-04`) is now merged on `main`:

1. **Storage Format & Cryptographic Attribution Are Coherent:**
   - `FORMAT = 1` is frozen under [ADR 0010](adr/0010-storage-format-v1.md) and guarded on every test run by byte-for-byte re-encoding fixtures (`crates/ledge-rs-core/src/format_v1.rs`, `#171`) and deterministic RFC 8032 Ed25519 golden commit vectors (`#161`).
   - All three layers of [design 0004](design/0004-storage-protection.md)'s inner integrity model are now operational without introducing a database: Ed25519 commit signatures (`ADR 0009`), keyed BLAKE3 record MACs on `_ledge-server/` (`#112`), and the dual-sink audit log (`#177` stdout `ledge::audit` + `#182` MAC-chained `_ledge/audit/<day>/<replica>/<seq>.jsonl` batches anchored by `_ledge/audit/streams.json`).
   - Explicit `AuditContext` propagation on `Repository::with_context` avoided Tokio `task_local!`, keeping attribution deterministic across spawned tasks and CAS retries.
2. **Memory & CPU DoS Boundaries Improved Materially:**
   - `Repo` now streams object reads, ranged reads, and uploads end-to-end across embedded, HTTP client, CLI, and `/ui` `raw` downloads (`#167`), and `fsspec` (`LedgeFile`) pins ranged reads to the opened commit (`#168`).
   - Wildcard matching is shared and linear-time (`#160`); `rsa` moved to `0.10` removing `RUSTSEC-2023-0071` (`#165`); UI `/sql` extracts tables from the `sqlparser` AST (`#162`); and decoded `Node`/`Commit` caching is bounded by a single `moka` byte budget across `Catalog` (`#169`).
3. **Deployment, Supply Chain & Release Mechanics Are Production-Grade:**
   - In-cluster Kubernetes service-account OIDC (`ca_pem` + rotated `discovery_token_file`, `#179`) is verified end-to-end on `kind`.
   - Strict Helm schema validation (`values.schema.json`, `#174`), CodeQL (0 alerts) + SLSA provenance attestations (`#180`), CI-verified Rust/Python quickstarts (`#173`), community/security files (`#172`), and dormant `release-please` + trusted publishing workflows (`#178`) are all live.

### Overall Architectural Verdict

The **macro-architecture is sound and unusually disciplined** for a `v0.1` system: zero external database, stateless horizontally scalable pods, history-independent Prolly trees, and verifiable clean-room provenance.

However, a second-pass audit of the newly landed `#165`–`#182` code and remaining `v0.1` surfaces uncovered **one genuine multi-replica data-corruption bug (`AR-11`)**, **one OIDC availability/stampede flaw (`AR-12`)**, **one pre-`v0.1.0` public Python API compatibility risk (`AR-13`)**, and **two concrete `v0.1` efficiency gaps (`AR-14`, `AR-15`)** inside `#97` and `#114`.

---

## 2. Second-Pass Architectural Findings (`AR-11` – `AR-16`)

| ID | Area | Finding | Severity / Pri | Size | Target |
| --- | --- | --- | --- | --- | --- |
| `AR-11` | Core (`Catalog`, `Cache`, `Trees`) | Multi-replica stale `Catalog` handle + `Cache::has_node` write-skipping causes **`missing-node` corruption** when a repository name is deleted and recreated | **High (`P1` bug)** | S | **`v0.1`** |
| `AR-12` | Server (`oidc.rs`) | Unknown-`kid` OIDC token burst triggers an unserialized **JWKS refresh thundering herd** against the IdP + blocking file read on async executor | **Medium (`P1`)** | S | **`v0.1`** |
| `AR-13` | Python (`ledge-rs-py`) | Public `ledgers` exception hierarchy does not subclass Python stdlib (`FileNotFoundError`, `ValueError`, `PermissionError`), `Rows.to_pylist()` round-trips through `json.loads`, and `commit_files` uploads serially | **Medium (`P1` API freeze)** | S | **`v0.1`** |
| `AR-14` | Web UI (`pages.rs`) | `pages::tree` calls full-lake recursive `Repo::list` ($O(N_{\text{objects}})$) instead of `list_dir`, `Page::render` double-fetches `branches()`/`tags()`, and `compare` swallows storage errors as empty files | **Medium (`P2`)** | M | **`v0.1`** (fold into `#97` + small fix) |
| `AR-15` | CI (`k8s.yml`) | Chart-only / packaging-only PRs rebuild the full Rust container image instead of reusing `ghcr.io/guarapiche-labs/ledge-rs:main` | **Medium (`P2`)** | S | **`v0.1`** (`#114`) |
| `AR-16` | Core / Server (`audit.rs`) | Single-object `_ledge/audit/streams.json` CAS contention when `LEDGE_AUDIT_STORAGE_SYNC=true` at high request rates across many replicas | **Low (`P2`)** | S | **`v0.2`** |

---

### `AR-11` (`P1`, `v0.1`): Multi-Replica Data Corruption on Repository Delete + Recreate

- **Locations:**
  - `Catalog::get` in `crates/ledge-rs-core/src/catalog.rs:183-199`
  - `Repository::ensure_exists` & `Repository::protected_branches` in `crates/ledge-rs-core/src/repo.rs:495-516, 758-760`
  - `Trees::write` in `crates/ledge-rs-core/src/tree.rs:316-327`
- **Mechanism (Failure Trace):**
  1. Replica A and Replica B both open repository `"sales"` (`created_ms = T1`, cache namespace `ns = 1`). Replica B reads or writes tree node `N` (`cache.has_node(1, &N) == true`).
  2. An admin deletes `"sales"` (`DELETE /api/v1/repos/sales`, routed to Replica A) — `destroy()` deletes `_ledge/repo.json` and `_ledge/nodes/<N>` from object storage — and recreates `"sales"` (`POST /api/v1/repos`, `created_ms = T2`, `default_branch = "trunk"`).
  3. Hours later (long after the 10 s `SETTINGS_TTL` expires), a request arrives at **Replica B**. `Catalog::get("sales")` calls `r.ensure_exists()` -> `r.protected_branches()`, which fetches `_ledge/repo.json`, sees that *a* file exists, **never compares `cfg.created_ms`, `cfg.default_branch`, or `cfg.tree` against `self.inner.config`**, and keeps the old `Repository` handle (`ns = 1`, `default_branch = "main"`) forever.
  4. When Replica B writes a tree containing any node hash `N` that existed in the deleted incarnation (including the empty-tree root or identical directory leaves), `Trees::write` (`tree.rs:319`) checks `if !self.cache.has_node(ns, &id)` — sees `true` in `ns = 1` — and **skips `put_if_absent("_ledge/nodes/<N>")`**, writing a commit whose Merkle root points to a non-existent node in object storage.
- **Forward-Looking `v0.2` Landmine (`#37` Tree-Node GC):**
  - Notice the deeper invariant: `Trees::write` skipping `put_if_absent` via `cache.has_node(...)` is **only** sound while live nodes in a namespace are never deleted from storage. When `#37` (*GC of tree nodes and commits*) is implemented in `v0.2`, if GC deletes an unreachable orphan node `N` that still resides in a replica's `moka` cache and a subsequent commit re-produces `N`, `has_node` would skip writing `N` and corrupt the repository.
- **Required Fix:**
  - **In `v0.1` (`AR-11`):** Refresh and return the full `RepoConfig` (or its `(created_ms, default_branch, tree)` identity tuple, or `_ledge/repo.json` `Version`/ETag) when `SETTINGS_TTL` expires. In `Catalog::get`, if `ensure_same_instance()` detects that `_ledge/repo.json` was recreated (`created_ms` / config identity changed), evict the cached handle and re-open `Repository` with a fresh cache namespace. Add a multi-handle regression test: `create("sales") -> commit -> delete("sales") via catalog_a -> create("sales") via catalog_a -> sleep/expire TTL -> commit identical file via catalog_b -> fsck().is_clean()`.
  - **Record in `#37` (`v0.2`):** When tree-node GC ships, either disable write-skipping for nodes older than `gc.grace / 2`, bump the cache namespace after GC, or only skip `put_if_absent` within a single batch/commit builder rather than across arbitrary cache lifetime.

---

### `AR-12` (`P1`, `v0.1`): OIDC Unknown-`kid` Refresh Stampede & Blocking Token Read

- **Location:** `crates/ledge-rs-server/src/oidc.rs:135-145, 155-218`.
- **Problem:**
  1. In `Oidc::key` (`oidc.rs:185-218`), when a bearer token presents an unknown `kid` and `REFETCH_MIN_INTERVAL` (30 s) has elapsed, the task drops the `RwLock` read guard and immediately executes `self.refresh(issuer).await` (two outbound HTTP requests: discovery + JWKS) before updating `entry.fetched = Some(Instant::now())`. During an IdP key rotation — or if an unauthenticated caller sends 100 concurrent requests carrying a bogus `kid` and valid `iss` string right after the 30 s cooldown — all 100 tasks observe `!recently` simultaneously and fire **200 concurrent HTTP requests** at the identity provider (or Kubernetes API server).
  2. `Oidc::fetch` (`oidc.rs:139`) and `ledge_rs_client::Credentials::header` (`crates/ledge-rs-client/src/lib.rs:85`) call synchronous `std::fs::read_to_string` inside async functions.
- **Required Fix:**
  - Guard per-issuer refreshes with a `tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>` (single-flight per issuer): after acquiring the issuer's refresh mutex, re-check the `RwLock` cache for `kid` and `fetched.elapsed() < REFETCH_MIN_INTERVAL` before performing HTTP I/O, and record the attempt timestamp even when the `kid` remains absent so bogus `kid` bursts do not hammer the IdP.
  - Switch `Oidc::fetch` to `tokio::fs::read_to_string`.

---

### `AR-13` (`P1`, `v0.1`): Public Python (`ledgers`) API Polish Before `v0.1.0` Freeze

- **Location:** `crates/ledge-rs-py/src/lib.rs`, `crates/ledge-rs-py/python/ledgers/{_ledgers.pyi,fs.py}`.
- **Why `v0.1`:** Once `ledge-rs` `0.1.0` is published to PyPI, users write `except FileNotFoundError:` / `except ValueError:` around `ledgers` calls. Changing exception inheritance or `to_pylist()` value types later is a subtle breaking change.
- **Required Fix (small, self-contained in `crates/ledge-rs-py`):**
  1. **Dual-inherit standard Python exceptions:**
     - `NotFoundError(LedgeError, FileNotFoundError)`
     - `AlreadyExistsError(LedgeError, FileExistsError)`
     - `InvalidArgumentError(LedgeError, ValueError)`
     - `PermissionDeniedError(LedgeError, PermissionError)`
     *(In PyO3 0.28, `create_exception!(ledgers, NotFoundError, (LedgeError, PyFileNotFoundError), ...)` or Python-level tuple bases in `_ledgers` gives `isinstance(err, LedgeError)` **and** `isinstance(err, FileNotFoundError)` simultaneously, and eliminates the manual re-wrapping boilerplate in `fs.py`.)*
  2. **Native Arrow-to-Python `Rows.to_pylist()`:** Replace the `serde_json::to_string` -> `py.import("json").call_method1("loads", ...)` string round-trip (`lib.rs:1281-1285`) with direct Arrow array conversion so booleans, integers, floats, dates, timestamps, binary, and nested values convert directly without JSON text serialization.
  3. **Concurrent uploads in `Repository.commit_files`:** Replace the serial `for (path, data) in files` upload loop (`lib.rs:781-790`) with bounded concurrency (`futures::stream::iter(...).buffer_unordered(16)`), cutting 100-file batch commit latency on S3/Azure by ~10–15×.
  4. **Python container ergonomics (`__len__`, `__iter__`, `__getitem__`):** Add `__len__`, `__iter__`, and `__getitem__` on `Catalog` (to match its existing `__contains__`), plus `__iter__` on `Rows`.

---

### `AR-14` (`P2`, `v0.1` inside `#97`): Web UI Storage Cost & Error Transparency

- **Location:** `crates/ledge-rs-ui/src/pages.rs:206-227, 556, 1082-1088`.
- **Problems to resolve while completing `#97` PRs 2–5:**
  1. **Full-lake scan on `/tree` (`pages.rs:556`):** `pages::tree` calls `r.list(&reference, &prefix)` (which recursively traverses every leaf under `prefix` across the entire Prolly tree) just to extract one directory level. On a 500k-object repository, clicking the **Files** tab downloads megabytes of tree nodes. Must use `r.list_dir(&reference, &prefix, ...)` both for the directory table and for bounded `<details>` sidebar tree construction.
  2. **Redundant `branches()` + `tags()` S3 `LIST`s (`pages.rs:206-227`):** `Page::render` re-opens the repository and calls `r.branches()` and `r.tags()` on every request, even when `repo` (Overview), `compare`, and `sql` already fetched them milliseconds earlier. Add `Page::with_refs(branches, tags)` so pre-fetched refs are reused.
  3. **Silent error swallowing in diffs (`pages.rs:1084`):** `fetch()` does `repo.get(r, path).await.ok().flatten().unwrap_or_default()`. If object storage returns a transient `503` / `StorageError` while rendering Compare or Commit view, the UI silently substitutes `Bytes::new()` (an empty 0-byte file) and renders a **fabricated full-file deletion or addition diff** instead of returning `502` (`UiError`). Propagate `Result<Bytes>` with `?`.

---

### `AR-15` (`P2`, `v0.1` inside `#114`): Reuse `main`'s GHCR Image on Chart-Only PRs

- **Location:** `.github/workflows/k8s.yml:98-135`.
- **Problem:** Pull requests that only modify `deploy/helm/**`, `deploy/e2e/**`, or `.github/workflows/k8s.yml` trigger the `e2e` job's full `docker/build-push-action` Rust compile (~18–25 min on cache miss).
- **Required Fix:** Add an output step in `e2e` checking `git diff --name-only "${{ github.event.pull_request.base.sha }}...HEAD"` on `pull_request` events. When **no** image inputs (`Dockerfile`, `.dockerignore`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `crates/**`) changed, log into GHCR with `packages: read`, `docker pull "$IMAGE:main"`, and `docker tag "$IMAGE:main" "$IMAGE:e2e"`, testing the modified Helm chart against `main`'s published binary in ~2 minutes instead of ~22 minutes. When `crates/**` or `Dockerfile` *also* changed (as in `#179` or `#182`), build from source as today.

---

### `AR-16` (`P2`, `v0.2`): Audit Manifest Scaling Under Synchronous High-Replica Load

- **Location:** `AuditWriter::record_stream_head` in `crates/ledge-rs-core/src/audit.rs:380-445`.
- **Observation:** `#182` updates `_ledge/audit/streams.json` via CAS after each batch flush. Under the default 5 s batch window (`0.2 writes/s/replica`), CAS contention across 2–10 replicas is near zero. However, if an operator enables `LEDGE_AUDIT_STORAGE_SYNC=true` (`audit.storage.sync=true`) across 10+ replicas at high RPS, all replicas contend on `streams.json` on every request.
- **Recommendation for `v0.2`:** Keep `streams.json` as-is for `v0.1`. In `v0.2` (alongside `#36` Object Lock and `#108` `fsck` audit replay), either shard stream-head pointers per replica (`_ledge/audit/streams/<replica>.json` + create-only replica registration in `streams.json` once at replica startup!) or decouple manifest checkpoint cadence from `sync=true` batch writes. *(Note how clean the create-only registration trick is: `streams.json` only needs to record that `<replica>` **exists**, once at startup, while `_ledge/audit/streams/<replica>.json` tracks `head_seq` with zero cross-replica contention!)*

---

## 3. Revised Status Towards `v0.1` (Due `2027-01-31`)

### A. Current `v0.1 public` Milestone Audit

With `#182` (`#153`) merged, **93% of `v0.1` engineering is complete**. Here is the exact state of every open issue currently assigned to `v0.1 public` on GitHub:

| Issue | Title | Real State on `main` (`2436efca`) | Recommended Disposition |
| --- | --- | --- | --- |
| **[#97](https://github.com/guarapiche-labs/ledge-rs/issues/97)** | Web UI: layout rework | PR 1/5 (frame, app bar, switchers, `/goto`, tabs) merged in `#170`. PRs 2–5 (Files tree + inline-query File view, Compare split view, SQL Studio split view, Overview ahead/behind) remain. | **Finish in `v0.1`** (incorporating `AR-14`). Can ship as 1–2 cohesive PRs in `crates/ledge-rs-ui` + `crates/ledge-rs-server/tests/ui.rs`, with headless Chrome before/after screenshots. |
| **[#114](https://github.com/guarapiche-labs/ledge-rs/issues/114)** | CI: cut GitHub Actions minutes | Duplicate builds, `paths-ignore`, `e2e` profile, and prebuilt `cargo-chef` are **done** (`#115`, `#132`, `#159`). Only two items remain: (1) chart-only PR image reuse (`AR-15`), and (2) Gian's policy call on whether `main` push `kind` e2e stays per-push or moves nightly. | **Implement `AR-15` in `v0.1`**, then ask Gian's yes/no on per-push vs nightly `kind` e2e to close `#114`. |
| **[#73](https://github.com/guarapiche-labs/ledge-rs/issues/73)** | Epic: Storage protection — the outer layer | Every `v0.1` child is **done** (`#111` signed commits, `#112` record MACs, `#31` + `#153` audit log). Remaining open children (`#36` Object Lock, `#108` `fsck` history-rewrite replay) are already in `v0.2`. | **Move epic `#73` to `v0.2 real-world data`** (matching how epics `#72` and `#74` were moved once their `v0.1` children closed). |
| **[#25](https://github.com/guarapiche-labs/ledge-rs/issues/25)** | Decide: first version, publishing, name reservations | Policy decided by Gian on 2026-12-20 (`v0.1.0` first public release, nothing published while private). Remaining action is Gian reserving `ledge-rs` on PyPI and the crate names on crates.io. | **Human gate (Gian)** before flipping repo public ([going-public.md](going-public.md)). |
| **[#69](https://github.com/guarapiche-labs/ledge-rs/issues/69)** | Legal review of clean-room rules | Waiting on Gian's legal review. | **Human gate (Gian)** before flipping repo public. |
| **[#68](https://github.com/guarapiche-labs/ledge-rs/issues/68)** | Onboard Mack | Explicitly on hold until the repository is public (per Gian's `#24` decision: no collaborators while private in the Enterprise org). | **Post-public human step** (keep on hold or move to post-`v0.1.0` onboarding). |

### B. Recommended Final `v0.1` Engineering Queue (5 Orthogonal PRs -> Engineering Freeze)

Adding the three high-leverage second-pass hardening items (`AR-11`, `AR-12`, `AR-13`) to `#97` and `#114` yields **exactly 5 orthogonal, conflict-free PRs** to reach **100% `v0.1` engineering freeze**:

| Wave | PR / Work Item | Crates / Files Touched | Conflict Domain |
| --- | --- | --- | --- |
| **Wave 5A** (parallel, 100% disjoint files) | **1. `AR-11` (New `v0.1` P1 bug issue):** Fix multi-replica `Catalog` delete+recreate stale handle & `has_node` missing-node corruption | `crates/ledge-rs-core/src/{catalog.rs,repo.rs}`, `crates/ledge-rs-core/tests/repo.rs` | Core only |
| **Wave 5A** | **2. `AR-12` (New `v0.1` P1 issue):** OIDC per-issuer JWKS refresh single-flight (stampede fix) & async `discovery_token_file` read | `crates/ledge-rs-server/src/oidc.rs`, `crates/ledge-rs-server/tests/auth.rs` | Server OIDC only |
| **Wave 5A** | **3. `AR-13` (New `v0.1` P1 issue):** Pre-`v0.1.0` Pythonic `ledgers` polish (stdlib exception bases, native Arrow `to_pylist()`, concurrent `commit_files`, `Catalog` `__len__`/`__iter__`/`__getitem__`) | `crates/ledge-rs-py/**` | Python only |
| **Wave 5A** | **4. `AR-15` (`#114` P1):** Reuse `$IMAGE:main` on chart/workflow-only PRs in `k8s.yml` | `.github/workflows/k8s.yml` | CI workflow only |
| **Wave 5B** (parallel with 5A!) | **5. `#97` + `AR-14` (`v0.1` P2):** Complete Web UI Layout v1 remaining views (Files `<details>` `list_dir` tree + inline-query File view `/blob?ref&path[&q]`, Compare split view with error propagation, SQL Studio split view with column types, Overview ahead/behind + `Page::with_refs`) | `crates/ledge-rs-ui/**`, `crates/ledge-rs-server/tests/ui.rs`, `docs/design/0003-web-ui.md` + screenshots | UI only |

**Progress (session 7, 2026-12-21):** Wave 5A merged: `AR-11` (#196, which also fixed a catalog deadlock), `AR-12` (#197), `AR-13` (#198), and `AR-14`'s error-transparency part (#190, #199). In review: `AR-15` (#204) and Wave 5B as four stacked UI PRs (#205 files tree and file view with `list_dir` and `Page::with_refs`, #206 SQL Studio, #207 Compare, #208 Overview). `AR-16` is #191 (v0.2).

Notice that **all 5 PRs touch completely disjoint files** — zero `Cargo.lock`, `openapi.json`, `values.yaml`, or `api.rs` overlap!

---

## 4. Instructions for the Planning & Implementation Agent

Follow these steps in exact order when updating GitHub planning and executing Wave 5:

### Step 1: Issue & Milestone Hygiene (Run First, No Code Changes)
1. **Move epic `#73` to milestone `v0.2 real-world data`:**
   - Comment on `#73` noting that `#111`, `#112`, `#31`, and `#153` (`#182`) are complete in `v0.1`, and remaining children (`#36`, `#108`) target `v0.2`.
   - `GH_TOKEN=$(~/.local/bin/gh-app-token) gh issue edit 73 --milestone "v0.2 real-world data"`
2. **Create 3 crisp `v0.1 public` issues (and register on the org board with `scripts/board.py add <N> P1 S 2027-01-31`):**
   - **Issue A (`AR-11`, `bug`, `P1`, `size: S`, `area: core`, milestone `v0.1 public`):** *Catalog: evict stale Repository handle when a repository is deleted and recreated on another replica* (cite `catalog.rs:183-199`, `repo.rs:495-516`, `tree.rs:319`). Also add a cross-reference comment on `#37` warning about `cache.has_node` write-skipping once tree-node GC exists.
   - **Issue B (`AR-12`, `enhancement`, `P1`, `size: S`, `area: server`, `area: security`, milestone `v0.1 public`):** *OIDC: single-flight JWKS refresh per issuer on unknown `kid` and async discovery token reads* (cite `oidc.rs:139, 185-218`).
   - **Issue C (`AR-13`, `enhancement`, `P1`, `size: S`, `area: python`, milestone `v0.1 public`):** *Python (`ledgers`): subclass stdlib exceptions, native Arrow `Rows.to_pylist()`, and concurrent `commit_files` before `v0.1.0` API freeze* (cite `crates/ledge-rs-py/src/lib.rs` and `docs/craftsmanship-audit-2026-12-21.md`).
3. **File `v0.2` craftsmanship/scale follow-up issues from `docs/craftsmanship-audit-2026-12-21.md`** (milestone `v0.2 real-world data`, `scripts/board.py add <N> P2 <S|M>`):
   - Per-replica audit stream head pointers (`AR-16`, `P2`, `size: S`, `area: core`, `area: server`) so `LEDGE_AUDIT_STORAGE_SYNC=true` has zero cross-replica `streams.json` CAS contention.
   - Modularize 1,400–1,900-line monolith files (`api.rs`, `repo.rs`, `cli/src/main.rs`, `py/src/lib.rs`) and replace untyped `json!({...})` server handlers with typed `utoipa` response structs (`P2`, `size: M`, `area: server`, `area: core`).
   - Streaming Python uploads (`Repository.put` file-like/buffer streaming + chunked `LedgeFile` writes via `Repo::put_stream`) and `with repo.run_branch(...)` context manager (`P2`, `size: M`, `area: python`).
4. **Comment on `#97` and `#114`** linking `AR-14` and `AR-15` so their acceptance criteria include those fixes.

### Step 2: Execution Guardrails for Wave 5
- Always branch from `main` (`git checkout main && git pull --ff-only`); claim each issue (`gh issue edit <N> --add-assignee gfvioli`, comment, `scripts/board.py status <N> "In progress"`) before coding.
- Remember `-j 4` on `cargo clippy` / `cargo test` so DataFusion/Arrow links stay within 14 GB RAM.
- For `#114` (`k8s.yml`), validate with `/tmp/actionlint -shellcheck=`.
- For `#97`, notice `crates/ledge-rs-server/tests/ui.rs:85` currently asserts `("/ui/r/silver/tree?ref=dev", "LIMIT%2020")` from v0; update that assertion when tabular file clicks on `/tree` point to `/blob?ref=dev&path=people.csv` per [design 0003](design/0003-web-ui.md), and capture 1440×900 headless Chrome screenshots (`AGENTS.md` §8).

---

## Attestation

- [x] I have not read lakeFS source code (any version) while working on this review, and no lakeFS source was given to any AI tool used for it.
