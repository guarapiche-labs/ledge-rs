# Audit log: who moved which ref, and what else changed

- **Status:** Accepted by Gian on 2026-12-20, with the answers under *Decisions* below. A further change (per-replica stream heads, #191) is accepted (PR #380) and not implemented yet; its section says so. **Implemented:** ref, request and admin events, stdout `ledge::audit` sink (#177), MAC-chained `_ledge/audit/` storage sink, `_ledge/audit/streams.json` replica manifest, `GET /api/v1/audit`, `ledge audit log` and `ledge audit verify` (#153).
- **Date:** 2026-12-19
- **Crates:** `ledge-rs-core` (a ref-update hook), `ledge-rs-server` (events, sinks, API), `ledge-rs-cli` (`ledge audit`), Helm chart

## Problem

Storage only ever sees ledge's identity, so cloud audit logs can say "ledge wrote `refs/branches/main`" but never *for whom*. Design 0004, layer 4, asks for an **append-only audit log**: who, what, ref before and after, request id. It complements signed commits (ADR 0009, #111) and record MACs (#112). This is the third and last part of #31.

A second use: `fsck` can't detect **history rewrites** (#108), because `object_store` can't list object versions. A log of every ref move that ledge itself made gives `fsck` something to compare against: a ref whose current commit isn't the last one ledge recorded was moved by someone else.

## Design

### Events

JSON objects with a schema version. Three kinds:

| Kind | When | Fields (besides `v`, `kind`, `time`, `request_id`, `principal`) |
| --- | --- | --- |
| `ref` | Every time a branch or tag ref changes, emitted by **core** at the compare-and-swap that moves it. Also when uncommitted changes are discarded: `reset` has the same `before` and `after`, and, for one path or a prefix, lists the paths (#387). And when a deleted branch or tag is purged before its recovery window ends ([design 0024](0024-recovery-window.md)): `before` is the commit it kept | `repo`, `ref` (`branch:main`, `tag:v1`), `before` and `after` commit ids (`null` for create and delete), `op` (`commit`, `merge`, `reset`, `revert`, `create`, `delete`, `purge`, …) |
| `request` | Every API and UI request, **reads included** (`audit.reads`, default on), and every failed authentication. Health checks, metrics and static assets are not logged | `method`, `route` (the template, e.g. `/repos/{repo}/branches/{branch}/commits`), `repo`, `status`, `duration_ms`, `client` (peer address; `X-Forwarded-For` only from trusted proxies) |
| `admin` | Principals, keys, role bindings, repository settings, repository create and delete | `action` (`principal.create`, `key.create`, `binding.grant`, `settings.protected_branches`, …), `subject`, `details` (e.g. role and scope; **never** secrets) |

`principal` is `{name, kind, admin}`, as authenticated. Object contents are never logged.

**Paths.** A `ref` event lists the paths that changed when there are at most `audit.maxPaths` of them (default 100), and otherwise only the counts, with `paths_truncated: true`. A large commit can touch millions of paths, but the commit id points at them and the commit is signed. A `request` event carries the request's own path (for example the object read).

**Linking core events to requests (explicit `Identity`, no `task_local!`).** The server already creates a per-request repository handle via `Repository::with_identity(...)`. Attach optional audit metadata (`request_id`, principal `kind` and `admin` flag) directly to `Identity` (e.g. `Repository::with_request_context(...)`), and pass that `Identity` snapshot to `RepoOptions.observer: Option<Arc<dyn RefObserver>>` after every successful ref compare-and-swap with `(repo, ref, before, after, op, identity)`. Avoid Tokio `task_local!`: any `tokio::spawn` inside a handler or stream combinator silently drops task-locals and would lose principal attribution. Core stays free of HTTP types while every ref move carries deterministic attribution across retries and spawned tasks.

### Sinks (both in v0.1)

Both sinks are on by default, and both ship in **v0.1** (#31 and #153; decided 2026-12-20):

1. **Log:** one JSON line per event on the `ledge::audit` tracing target, to stdout, so the cluster's log pipeline ships it. It is cheap and needs no new storage. Its tamper resistance is the pipeline's.
2. **Storage (the authoritative record):** the log *inside* the lake, so the lake itself shows that no identity other than ledge's changed it. It is on by default and needs the integrity secret (#112). Without the secret, the server starts with the storage sink off, logs a loud warning, and reports `ledge_audit_storage_enabled 0`; the chart's notes say the same. Events are batched into create-only objects:
   ```text
   _ledge/audit/<yyyy-mm-dd>/<replica>/<seq>.jsonl
   ```
   - **Batching:** at most one write every 5 s per replica, or every 1,000 events, whichever comes first, so the request rate never becomes a write rate. With reads on, 1,000 requests/s is about one object per second per replica.
   - **Tamper evidence and replica-stream anchoring:** each batch carries a MAC keyed by the integrity secret (#112) and the hash of the previous batch of the same replica, so its stream is a **hash chain**. When Object Lock (#36) is off, an attacker with write access to the bucket could delete a whole ephemeral pod's `<replica>/` prefix. To detect that, the active replica stream heads are also recorded in a MAC-sealed manifest (`_ledge/audit/streams.json`, updated by CAS). With Object Lock on `_ledge/audit/` (#36), batches can't be deleted at all during retention.
   - **Durability, disclosed:** by default, events wait in memory until the next flush, so **a crash or a killed pod can lose up to one batch window (5 s) of audit events**. This is written in `docs/deploying.md`, logged at startup, and exported as `ledge_audit_flush_window_seconds`. `audit.storage.sync=true` writes each event before the response instead, trading latency for completeness. **GC never touches `_ledge/audit/`**; retention is a bucket lifecycle rule.
   - **A failed flush loses nothing and writes nothing twice (#362):** a batch whose write failed is kept as it was sealed and retried first, under the same key with the same bytes. If the key then holds exactly those bytes, the failed write had been applied, and the stream goes on. Different bytes at the key are never overwritten (`corrupt`). A stored batch whose manifest update failed is not written again; the next flush records its head.

### Reading and verifying

- `GET /api/v1/audit?since=…&repo=…&kind=…` (global **admin** only) and `ledge audit log [--repo r] [--since 24h] [--json]` read the storage sink.
- `ledge audit verify` checks every replica's chain and MACs and reports gaps and forgeries. It can run while replicas write: it reads the manifest first and lists the batches after, and a writer stores a batch before recording its head, so a flush in between never looks like tampering (#383).
- **`fsck` (#108):** replays the `ref` events per ref. A ref whose current commit differs from the last audited `after` is reported as `ref-moved-outside-ledge`, with both commit ids. Only refs created while the audit log was on are checked.

### Next: per-replica stream heads (#191, AR-16)

> **Status of this section:** accepted (PR #380), not implemented yet. Everything above describes `main`.

**Problem.** Every batch updates `_ledge/audit/streams.json` with compare-and-swap (`record_stream_head`). At the default 5 s window, that is 0.2 writes per second per replica, and contention is negligible. With `audit.storage.sync=true`, every request writes a batch, so every replica races on that one object for every request. Each lost race re-reads, re-verifies the MAC and retries, and after 16 losses the flush fails. Ten replicas at a few hundred requests per second each make the manifest the bottleneck of the whole service.

**Design.**
1. **Registration, once per replica.** A replica's **first** successful batch records its entry in `streams.json` as today, but as a **registration**: `head_seq: 0`, `head_key: "_ledge/audit-heads/<replica>.json"`, `head_hash: ""`. That is one compare-and-swap per replica lifetime. `streams.json` keeps its schema and its MAC.
2. **Heads in a file of their own.** Every batch, including the first, writes the replica's head to `_ledge/audit-heads/<replica>.json`: a `StreamHead` with a MAC bound to that key, written with a plain put. The replica is its only writer, so there is no contention, and no compare-and-swap is needed. The #362 rules apply unchanged: a stored batch is never re-queued, and a missed head is written at the next flush.
   - **Its own prefix, not `_ledge/audit/streams/`:** a released `ledge audit verify` reports every object under `_ledge/audit/` that isn't a batch as `unexpected-object`, so it would report tampering on every upgraded lake. Heads are also rewritten all the time, while batches are write-once: keeping them apart lets Object Lock (#36) cover the batches only.
3. **Write order, strict.** Each step completes before the next starts:
   - **W0** PUT the batch;
   - **W1** PUT `_ledge/audit-heads/<replica>.json`;
   - **W2** (the first time only) CAS the registration into `streams.json`.
4. **Read order, strict, the reverse.** The verifier (`ledge audit verify`, `verify_audit_log`) does:
   - **V1** GET `streams.json`;
   - **V2** LIST and GET the heads;
   - **V3** LIST the batches, then read them.

   Whatever the verifier sees at one step was written after what it looks for at the next, so a live replica can't cause a false alarm: a registration seen at V1 has its head at V2 (W1 < W2 < V1 < V2), and a head seen at V2 has its batch at V3 (W0 < W1 < V2 < V3). Batches newer than their head are expected, and accepted. V1 before V3 is already how `main` works since #383.
5. **What is reported:**

   | Finding | When | Result |
   | --- | --- | --- |
   | `stream-head-missing` | a registration entry (`head_seq` 0, `head_key` under `_ledge/audit-heads/`) has no head file | problem |
   | `stream-head-mac-invalid` | a head file's MAC is missing or wrong, registered or not | problem |
   | `stream-truncated` | the batches end before the head's `head_seq`, or its hash doesn't match | problem |
   | `stream-unregistered` | a head file or batches with **no** entry in `streams.json` | **notice**, never a failure |

   Entries with a `head_seq` above 0 (replicas written by an earlier version) are checked exactly as today.
   - **`stream-unregistered` is a notice** because it has an innocent cause that no re-read can rule out: a replica between W1 and W2, or one that crashed there and will never register. The verifier re-reads `streams.json` once before reporting it, which removes most of the first kind. The stream itself is still verified in full (its chain, its MACs, and its head), and nobody can forge a valid one without the integrity secret.
   - **Notices** are a new list, `AuditVerifyReport::notices`, printed after the problems. They don't change `is_clean()` or the exit code. The field is additive in JSON (`serde(default)`), but breaks Rust code that builds the struct literally, so it ships in a minor release.

**Why registration lives in `streams.json`.** It keeps "a replica existed" in the one MAC-sealed object that an attacker can't edit without the integrity secret. Deleting a replica's head file and its tail batches is detected, because the registration still requires the file. Deleting a whole replica (batches and head file) is detected as `stream-deleted`, as today.

**Mixed versions during a rolling upgrade.**
- **Old writers** rewrite `streams.json` whole, and keep every entry they don't own as they read it. Registration entries use only the existing fields, so they survive an old writer's rewrite, and its MAC covers them.
- **Old verifiers** see registration entries with `head_seq` 0. They can't detect tail truncation of new replicas (they never read head files), but report nothing false: `0 < max_seq` passes their checks, and the head files are outside the prefix they list. Upgrade `ledge audit verify` with the server.
- **No schema bump:** `AUDIT_SCHEMA` stays 1, and `_ledge/audit/` is server state that ADR 0010 lets evolve.

**Limits, unchanged by this proposal.** An attacker who can write to the bucket and keeps old object versions could put back an **older**, validly MAC'd head file or `streams.json`, and so hide a truncated tail. That is true of today's manifest too. Only Object Lock on `_ledge/audit/` (#36), or an anchor outside the bucket, prevents it.

**Tests.**
- **Sync mode across replicas:** many writers on one store with `sync`, and no flush ever fails with `audit stream manifest contended`. On `main`, one does at enough writers, and the test reproduces that first.
- **Each new problem kind** (`stream-head-missing`, `stream-head-mac-invalid`), and **truncation detected through a head file**.
- **A verify during a first flush,** paused between each pair of steps (W0/W1, W1/W2, and V1/V2, V2/V3): never a problem, at most the `stream-unregistered` notice, and exit code 0.
- **A replica that crashed between W1 and W2:** a notice on every later verify, never a failure.
- **A busy log:** #383's stress test (replicas flush while verifies run), in sync mode.
- **A mixed-version manifest:** a v0.1-style entry and a registration entry side by side both verify, and an old-style writer's rewrite keeps the registration. The released verifier's rules (nothing unexpected under `_ledge/audit/`) hold on an upgraded lake.

**Decisions (Gian, 2026-12-25, #380).** The write and read orders are part of the design. `stream-unregistered` is a notice, never a failure.

### Chart

`audit.log` (default `true`), `audit.storage.enabled` (default `true`; effective only with the integrity secret, #112), `audit.storage.flushSeconds` (5), `audit.storage.sync` (`false`), `audit.reads` (`true`), `audit.maxPaths` (100), and `audit.trustedProxies` (CIDRs whose `X-Forwarded-For` is believed).

## Alternatives considered

- **One object per event:** simple, but every request becomes a storage write (cost, latency, and many small objects).
- **Appending to one object with compare-and-swap:** S3 has no append, and rewriting a growing object under contention from all replicas doesn't scale.
- **A database:** ledge's rule is that all state lives in object storage (ADR 0004).
- **Logging in the HTTP layer only:** it can't see *before* and *after* for operations that retry or move refs in several steps; the core hook can.
- **Signing batches with the commit-signing key** instead of a MAC: also possible, and verifiable without the secret. It is held back to keep one key per purpose; revisit if third parties should verify the log.

## Decisions (Gian, 2026-12-20)

1. **Defaults:** both sinks on. The storage log is what proves that no identity other than ledge's tampered with the repositories, so it is not optional in a normal deployment. It is moved into v0.1 with #153.
2. **`sync` mode:** losing up to one 5 s window on a crash is acceptable by default, **as long as it is disclosed** (docs, startup log, metric). `sync=true` stays available.
3. **Paths:** logged for small commits (up to `audit.maxPaths`, default 100); otherwise counts only. Without paths, observability is lost.
4. **Reads:** logged too (`audit.reads`, default on), for full observability.

**Does this need a database? No.** The log is append-only, written in batches, and read rarely: by time range, by repository, or end to end for verification. Create-only JSONL objects under `_ledge/audit/<day>/<replica>/` fit that pattern:
- **Writes:** one object per replica every 5 s (or per 1,000 events), whatever the request rate.
- **Reads:** a time-range query lists one day's prefix.
- **Tamper evidence:** MACs and hash chains, with Object Lock where available.
- **Retention:** a bucket lifecycle rule.

A database would add the stateful component that ADR 0004 rules out, and would be a second store to protect. For analytics, the batches are plain JSON lines: SQL Studio (DataFusion) can query them, and the stdout sink feeds any SIEM or log store that is already in place. Revisit only if interactive search over months of high-volume read events becomes a requirement. Even then, the answer would be an export to an existing log store, not a database inside ledge.

## Sources

No external sources: the design follows ledge's own threat model (design 0004), ADR 0009 and #112. Hash chains and MACs over log batches are standard techniques.

- [x] I did not consult lakeFS source code (any version) for this design.
