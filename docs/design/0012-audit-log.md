# Audit log: who moved which ref, and what else changed

- **Status:** Draft, for review (no code yet)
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
| `ref` | Every time a branch or tag ref changes, emitted by **core** at the compare-and-swap that moves it | `repo`, `ref` (`branch:main`, `tag:v1`), `before` and `after` commit ids (`null` for create and delete), `op` (`commit`, `merge`, `reset`, `revert`, `create`, `delete`, …) |
| `request` | Every mutating API request (`POST`/`PUT`/`PATCH`/`DELETE`), and every failed authentication | `method`, `route` (the template, e.g. `/repos/{repo}/branches/{branch}/commits`), `repo`, `status`, `duration_ms`, `client` (peer address; `X-Forwarded-For` only from trusted proxies) |
| `admin` | Principals, keys, role bindings, repository settings, repository create and delete | `action` (`principal.create`, `key.create`, `binding.grant`, `settings.protected_branches`, …), `subject`, `details` (e.g. role and scope; **never** secrets) |

`principal` is `{name, kind, admin}`, as authenticated. Object contents and paths are not logged: a commit's paths can run to millions. The commit id points at them, and the commit is signed.

**Linking core events to requests (explicit `Identity`, no `task_local!`).** The server already creates a per-request repository handle via `Repository::with_identity(...)`. Attach optional audit metadata (`request_id`, principal `kind` and `admin` flag) directly to `Identity` (e.g. `Repository::with_request_context(...)`), and pass that `Identity` snapshot to `RepoOptions.observer: Option<Arc<dyn RefObserver>>` after every successful ref compare-and-swap with `(repo, ref, before, after, op, identity)`. Avoid Tokio `task_local!`: any `tokio::spawn` inside a handler or stream combinator silently drops task-locals and would lose principal attribution. Core stays free of HTTP types while every ref move carries deterministic attribution across retries and spawned tasks.

### Sinks and milestone split (`v0.1` vs `v0.2`)

At least one sink is always on; delivery is split across `v0.1` ([#31](https://github.com/guarapiche-labs/ledge-rs/issues/31)) and `v0.2` ([#153](https://github.com/guarapiche-labs/ledge-rs/issues/153)):

1. **Log (default; ships in `v0.1`, closes #31):** one JSON line per event on the `ledge::audit` tracing target, to stdout, so the cluster's log pipeline ships it. It is cheap and needs no new storage. Its tamper resistance is the pipeline's.
2. **Storage (opt-in; ships in `v0.2` under #153, recommended with #36):** events are batched into create-only objects:
   ```text
   _ledge/audit/<yyyy-mm-dd>/<replica>/<seq>.jsonl
   ```
   - **Batching:** at most one write every 5 s per replica, or every 1,000 events, whichever comes first, so the request rate never becomes a write rate.
   - **Tamper evidence and replica-stream anchoring:** each batch carries a MAC keyed by the integrity secret (#112) and the hash of the previous batch of the same replica, so its stream is a **hash chain**. To prevent an attacker with bucket write access (when Object Lock #36 is off) from deleting an entire ephemeral pod's `<replica>/` prefix undetected, active replica stream heads are also recorded in a MAC-sealed manifest (`_ledge/audit/streams.json`, updated by CAS). With Object Lock on `_ledge/audit/` (#36), batches can't be deleted at all during retention.
   - **Durability:** events wait in memory until the next flush, so a crash loses at most one batch window. `audit.storage.sync=true` writes each event before the response, trading latency for completeness. **GC never touches `_ledge/audit/`**; retention is a bucket lifecycle rule.

### Reading and verifying

- `GET /api/v1/audit?since=…&repo=…&kind=…` (global **admin** only) and `ledge audit log [--repo r] [--since 24h] [--json]` read the storage sink.
- `ledge audit verify` checks every replica's chain and MACs and reports gaps and forgeries.
- **`fsck` (#108):** replays the `ref` events per ref. A ref whose current commit differs from the last audited `after` is reported as `ref-moved-outside-ledge`, with both commit ids. Only refs created while the audit log was on are checked.

### Chart

`audit.log` (default `true`), `audit.storage.enabled` (default `false`), `audit.storage.flushSeconds`, `audit.storage.sync`, and `audit.trustedProxies` (CIDRs whose `X-Forwarded-For` is believed). Turning on the storage sink requires the integrity secret (#112).

## Alternatives considered

- **One object per event:** simple, but every request becomes a storage write (cost, latency, and many small objects).
- **Appending to one object with compare-and-swap:** S3 has no append, and rewriting a growing object under contention from all replicas doesn't scale.
- **A database:** ledge's rule is that all state lives in object storage (ADR 0004).
- **Logging in the HTTP layer only:** it can't see *before* and *after* for operations that retry or move refs in several steps; the core hook can.
- **Signing batches with the commit-signing key** instead of a MAC: also possible, and verifiable without the secret. It is held back to keep one key per purpose; revisit if third parties should verify the log.

## Open questions (for Gian)

1. **Defaults:** log sink on and storage sink off (as proposed), or both on when the integrity secret is configured?
2. **`sync` mode:** is losing up to 5 s of audit events on a crash acceptable by default?
3. **Paths:** log only counts (as proposed), or the paths of small commits too?
4. **Scope of `request` events:** mutating requests and failed logins only (as proposed), or reads too (much more volume)?

## Sources

No external sources: the design follows ledge's own threat model (design 0004), ADR 0009 and #112. Hash chains and MACs over log batches are standard techniques.

- [x] I did not consult lakeFS source code (any version) for this design.
