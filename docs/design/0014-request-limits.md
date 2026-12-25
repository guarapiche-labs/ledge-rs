# Request limits: rate limiting and body sizes

- **Status:** Accepted (Gian, 2026-12-22). Implemented: the server part (#222), the client's retry after `Retry-After` (#223) and the chart values (#224)
- **Date:** 2026-12-22
- **Crates:** `ledge-rs-server` (limits), `ledge-rs-client` and `ledge-rs-py` (retry on 429), Helm chart (values)
- **Issue:** #45 (pulled into v0.1 by Gian, 2026-12-22)

## Problem

`ledge-server` has no limit on how often a client may call it, and only an implicit limit on request bodies. For a "memory- and DoS-hardened" v0.1, three gaps matter, in this order:

1. **Bad credentials are expensive, and no account is needed to send them.**
   - Successful checks are cached for 60 s (`identity.rs`), but **failed checks are not**.
   - An unknown key id costs one object-storage read.
   - A known key id with a wrong secret runs Argon2id (`principals::verify_secret`): about 19 MiB of memory (the `argon2` default `m_cost`) and tens of milliseconds of CPU.
   - Argon2 runs on Tokio's blocking pool, which allows up to 512 threads, so concurrent bad requests can reach about 9.7 GiB.
   - `POST /ui/login` has the same cost.
2. **One principal can monopolise a replica.** A runaway pipeline (a retry loop, an `fsspec` reader without caching) shares each pod with every other user.
3. **Body sizes are implicit.**
   - JSON bodies are capped at 2 MiB, but only because that is axum's default (`DefaultBodyLimit`). No setting controls it, and nothing tests it.
   - Object uploads stream with no limit, by design (design 0002, "no size limit and memory stays constant"). That is right for a data lake, but some operators will want a ceiling.

## Design

### 1. Failed-authentication limit (per client IP, before Argon2)

- **Client IP:** taken from the peer address, or from `X-Forwarded-For` when the peer is a trusted proxy. This reuses `audit.rs`'s existing resolver and its setting, `LEDGE_AUDIT_TRUSTED_PROXIES`, which now feeds both the audit log and the limits. *(Implementation: the name is kept; no alias.)*
- **Key:** the client IP; for IPv6, its **/64** (the block one host or subscriber usually gets), so rotating addresses inside it doesn't reset the count. IPv4-mapped IPv6 addresses count as IPv4. The audit log keeps the full address. *(#283)*
- **Charging:** each **failed** authentication charges the key's bucket. Successful ones are free, so a busy, correctly configured pipeline is never affected.
- **Refusing, only before expensive work** *(revised in #283, approved by Gian 2026-12-23)*: when a bucket is empty, requests from that address that carry credentials get only the **cheap** checks, until the bucket refills:
  - an access key verified in the last 60 s (the verification cache) is accepted;
  - a token signed by a key already fetched from its issuer is checked (a signature check, no request to the issuer);
  - anything else (a key that needs Argon2, a token whose key would need fetching) gets `429` with no work done.

  The first version refused **every** request with credentials from a limited address. Behind an ingress without trusted proxies, or behind NAT, one failing client then locked out every client at that address, including valid keys that cost nothing to check. This applies to the API and to `POST /ui/login`. Requests without credentials are already cheap (`401` with no hashing).
- **The chart** warns at install (`NOTES.txt`) when the ingress is on and `audit.trustedProxies` is empty.
- **Concurrency cap:** independently, a process-wide semaphore limits concurrent Argon2 runs (verifications and key creation) to the number of CPUs, minimum 2. Waiting requests queue. This caps memory at about 19 MiB × CPUs, whatever the traffic.
- **Default:** 30 failures per minute per IP, burst 30.

### 2. Per-principal rate limit (after authentication)

- **Algorithm:** a GCRA token bucket keyed by principal name, after `authenticate` and before the handler. The `Principal` comes from the API middleware or, for `/ui`, from the session.
- **Cost:** one token per request. Weighting expensive operations (merge, commit, diff) is left for later. Those already cost one request each, and admin-only operations (`gc`, `fsck`) are rare.
- **Defaults:** **200 requests per second per principal, burst 1,000**. That is generous enough for `fsspec`/DuckDB ranged reads of a Parquet file (dozens of range requests in a burst) and for the UI.
- **Admins:** not exempt by default. One setting can exempt named principals (e.g. a bulk importer).
- **No authentication:** with `--auth none` (local development, one user), this limit is **off** by default.

### 3. Body limits

- **JSON and form bodies:** an explicit `DefaultBodyLimit`, `LEDGE_MAX_JSON_BODY_MIB`, default **2 MiB** (today's value). Too large returns `413`.
- **Object uploads** (`PUT …/objects`, multipart `upload`):
  - `LEDGE_MAX_OBJECT_MIB`, default **0 = unlimited** (today's behavior).
  - When set, `Content-Length` above the limit is refused before reading. A chunked body is counted as it streams, and the stream fails when it passes the limit.
  - The core already aborts the multipart upload when the stream errors (`store.rs`), and the entry is only staged after a complete upload, so nothing partial is left behind.

### Where the state lives, and multiple replicas

- **In memory, per replica:** a map from key to the GCRA "theoretical arrival time" (one `Instant` per key), capped at 100,000 keys, so memory is bounded even under IP spraying. When the map is full, keys whose limit has fully recovered are swept, at most once a second; if it is still full, an arbitrary key is dropped. No insert scans the map more often than that, so a client spraying new keys can't make every request scan 100,000 entries under the lock (#283).
- **Effective limits scale with replicas:** with N replicas behind a load balancer, a principal gets up to N × the configured rate. This is documented, not hidden.
- **No shared limits:** they would need shared state, either object-storage writes per request (far too expensive) or an external store (ADR 0004 rules that out). Per-replica limits still achieve both goals: no single pod can be monopolised or exhausted.

### Responses, clients and observability

- **`429` responses:** RFC 9457 `problem+json` with `type: …/errors#rate-limited`, plus `Retry-After` in whole seconds (rounded up). The `rate-limited` and `payload-too-large` types are added to `docs/errors.md`. The OpenAPI document lists `429`/`413` on the affected operations.
- **Clients:** `ledge-rs-client` (and so the CLI and Python, which use it) **retries `429`**:
  - up to 3 times;
  - waiting the `Retry-After` time (capped at 30 s), with jitter;
  - only for idempotent requests or ones that never reached the handler. A `429` always means "not executed", so retrying a `POST` is safe.

  This keeps short bursts invisible to users.
- **Metrics:**
  - `ledge_http_rate_limited_total{limit="principal"|"auth_failures"}`, with no principal label (cardinality);
  - `ledge_http_body_too_large_total{kind="json"|"object"}`;
  - `ledge_auth_verifications_waiting` (the semaphore's queue length).
- **Logs:** one `warn` per principal or IP per minute while it is limited, with the principal and client IP. It is not an audit event, because nothing changed.

### Configuration (server flags, env, Helm)

| Setting | Env | Default | Helm value |
| --- | --- | --- | --- |
| Per-principal rate | `LEDGE_RATE_LIMIT_RPS` | 200 (0 = off; off with `--auth none`) | `limits.rate.perSecond` |
| Per-principal burst | `LEDGE_RATE_LIMIT_BURST` | 1000 | `limits.rate.burst` |
| Exempt principals | `LEDGE_RATE_LIMIT_EXEMPT` | none | `limits.rate.exempt` |
| Failed auths per IP per minute | `LEDGE_AUTH_FAILURES_PER_MINUTE` | 30 (0 = off) | `limits.authFailuresPerMinute` |
| JSON body | `LEDGE_MAX_JSON_BODY_MIB` | 2 | `limits.maxJsonBodyMiB` |
| Object size | `LEDGE_MAX_OBJECT_MIB` | 0 (unlimited) | `limits.maxObjectMiB` |

Every new value goes into `values.yaml` and `values.schema.json` (AGENTS.md 8).

### Implementation plan (one PR per crate, after approval)

1. **Server:** the limiter module, the middleware order, the Argon2 semaphore, body limits, metrics, `errors.md`, OpenAPI, flags. Tests:
   - the 31st bad key from one IP gets `429` without hashing (counted with a test hook);
   - a principal over its burst gets `429` with `Retry-After`, and others are unaffected;
   - 2 MiB + 1 of JSON gets `413`;
   - an object above `LEDGE_MAX_OBJECT_MIB` gets `413`, and the branch has no uncommitted change.
2. **Client and Python:** retry on `429`, with a test against a server configured with a tiny limit.
3. **Chart:** values and schema, and a `kubeconform` case.

## Alternatives considered

- **`governor` crate (MIT/Apache-2.0) instead of an in-house GCRA.** It is a mature keyed limiter, but its keyed store needs periodic `retain_recent` calls anyway, and the whole algorithm is about 40 lines. An in-house version avoids a dependency and keeps the bounded-map policy in our hands. Either is acceptable; see open question 4.
- **Limits in the ingress (NGINX `limit_req`, Envoy).** Good as an outer layer, and `deploying.md` will mention it, but the ingress can't see principals, and it doesn't protect the Argon2 path from in-cluster callers.
- **Caching failed verifications.** This would make repeated *identical* bad keys cheap, but an attacker varies the key. The per-IP failure limit and the semaphore address the real cost.
- **Cluster-wide limits.** They need shared state (see above). Rejected for v0.1.

## Decisions (Gian, 2026-12-22)

1. **Limits are on by default** when authentication is on, at the numbers above: 200 requests/s and burst 1,000 per principal per replica, and 30 failed authentications per minute per IP. Every limit is configurable, and `0` turns it off (see *Configuration*).
2. **The maximum object size stays unlimited** by default (`LEDGE_MAX_OBJECT_MIB=0`).
3. **Client retry on `429` ships in the same wave** (`ledge-rs-client`, and so the CLI and Python).
4. **An in-house GCRA, not `governor`,** as long as it stays small. The algorithm is about 40 lines. The bounded key map and its sweep add some more, and the server PR reports the real size.

## Sources

The design is our own. The HTTP semantics come from these public standards and docs (cited from the agent's knowledge; not fetched in this session):

| Source | Accessed | What it informed |
| --- | --- | --- |
| RFC 6585 §4 (`429 Too Many Requests`) | from knowledge | status code |
| RFC 9110 §10.2.3 (`Retry-After`), §15.5.14 (`413 Content Too Large`) | from knowledge | headers, status codes |
| RFC 9457 (problem details) | from knowledge | error body, as elsewhere in ledge (`docs/errors.md`) |
| GCRA (generic cell rate algorithm), as described in public literature and the `governor` crate docs | from knowledge | the limiter algorithm |
| axum `DefaultBodyLimit` docs (axum 0.8) | from knowledge | today's implicit 2 MiB JSON limit |

- [x] I did not consult lakeFS source code (any version) for this design.
