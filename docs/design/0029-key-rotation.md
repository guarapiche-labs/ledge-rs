# Service-principal key rotation: expiry, last-used timestamps, and warnings

- **Status:** Implemented (#66)
- **Date:** 2027-01-01
- **Crates:** `ledge-rs-server` (`principals`, `identity`, `api`, `ui`, `openapi`), `ledge-rs-ui` (layout banner), `deploy/helm/ledge` (`PrometheusRule`)
- **Issue:** [#66](https://github.com/guarapiche-labs/ledge-rs/issues/66)

## Problem

Long-lived service-principal access keys accumulate in deployments and have no built-in lifecycle controls. Operators need optional expiry dates, sampled last-used tracking to identify stale keys without writing to storage on every request, and advance warnings before an active key stops working.

## Design

### Storage layout and integrity

- **Expiry (`expires_ms`):** `AccessKey.expires_ms` (`Option<i64>`, Unix milliseconds) lives inside the existing MAC-sealed `_ledge-server/principals/<name>.json` record, so tampering with an expiry date is caught by `LEDGE_INTEGRITY_KEY` (design [0004](0004-storage-protection.md)). It uses `#[serde(default, skip_serializing_if = "Option::is_none")]`, keeping non-expiring records byte-for-byte identical to existing deployments.
- **Last-used timestamps:** stored separately and unsealed under `_ledge-server/key-usage/<access_key_id>` as `{"last_used_ms": <i64>}`. Because this record is informational only and never trusted for authentication or expiry, it carries no MAC and corrupt or missing records degrade cleanly to `null`. Writes are throttled per key per pod to at most once per hour. Key and principal deletion clean up the corresponding usage object (best-effort, logging a warning on failure).
- **Bootstrap admin key:** never expires (`expires_ms: None`).

### Error handling and enforcement

- **Same error as a wrong key:** an expired key returns `401 invalid access key`, identical to an unknown key ID or wrong secret. This avoids leaking whether a key ID exists or has expired to unauthenticated callers.
- **Check before Argon2 and evict immediately:** expiry is checked before calling Argon2 (in `PrincipalStore::verify_key_at`) so expired clients cannot consume Argon2 concurrency slots (design [0014](0014-request-limits.md)). Cached verifications in `KeyCache` also check `key_expires_ms` and evict immediately on expiry, preventing the 60 s cache TTL from extending access past `expires_ms`.
- **UI session cookies:** carry an optional 6th `key_id` field (backward-compatible with 5-field cookies) so browser sessions backed by an expired or revoked key terminate immediately rather than lasting until the 8 h cookie expires.

### API and 14-day advance warnings

- **Creating keys:** `POST /api/v1/principals/{name}/keys` accepts an optional JSON body with either `expires_ms` or `expires_in_seconds` (mutually exclusive, strictly in the future). Omitting the body (or sending empty / `null`) creates a non-expiring key. Expiry cannot be changed after creation: rotate by creating a new key and revoking the old one.
- **Listing keys:** global admins can call `GET /api/v1/keys` (separate from `/api/v1/principals/{name}` because `keys` is a valid principal name) with `unused_for`, `expiring_within`, and `expired` filters. Never-used keys measure `unused_for` from `created_ms`.
- **Warnings (14 days before expiry, active keys only):**
  - Throttled `tracing::warn!` log per key per pod.
  - Prometheus counter `ledge_auth_expiring_key_uses_total{principal, key}`.
  - Helm `PrometheusRule` alert `LedgeKeyExpiringSoon` (including first-sample detection via `unless ... offset 1h`).
  - Web UI `.notice.warn` banner for users signed in with an expiring access key (no extra storage reads on session refresh).

### Upgrade and rollback risk

Older `ledge-server` versions do not know the `expires_ms` field on `AccessKey`:

- **With record integrity enabled (`LEDGE_INTEGRITY_KEY`):** an older server drops `expires_ms` when deserializing and re-serializing the principal record to verify its MAC. The MAC no longer matches, so the older server **rejects the entire principal record, including its other (non-expiring) keys**.
- **With record integrity disabled:** an older server silently ignores `expires_ms` and **keeps accepting keys after they expire**.

**Required procedure:** upgrade every server replica before creating any key with an expiry. Before rolling back to an older version, revoke every key that has `expires_ms` set.

## Decisions (Gian, 2026-12-29, #66)

1. Expiry is optional and set when a key is created. No expiry by default, and never for the bootstrap admin key.
2. An expiry date can't be changed. Create a new key instead.
3. "Last used" is accurate to about an hour, stored separately, and informational only.
4. Warn from 14 days before a key in use expires: log, metric, in the UI to the user (if a person), and chart alert.

## Alternatives considered

- **Storing `last_used_ms` inside `principals/<name>.json`:** would contend with concurrent key management CAS writes and require re-MACing principal records on hourly usage updates, violating decision 3.
- **Allowing `PATCH` on a key's expiry:** rejected by decision 2; immutable expiry keeps rotation simple and auditable.
- **Returning a distinct `key-expired` error on `401`:** leaks key state to unauthenticated callers; returning the generic `invalid access key` message avoids that disclosure.

## Sources

No lakeFS material is involved.

| Source | Accessed | What it informed |
| --- | --- | --- |
| Gian's decisions in [#66](https://github.com/guarapiche-labs/ledge-rs/issues/66#issuecomment-8182415581) | 2027-01-01 | Optional immutable expiry, separate ~1 h `last_used`, 14-day multi-channel warning |
| Designs [0002](0002-service.md), [0004](0004-storage-protection.md), [0014](0014-request-limits.md) | 2027-01-01 | Service principal layout, MAC record integrity, Argon2 concurrency bounds |

- [x] I did not consult lakeFS source code (any version) for this design.
