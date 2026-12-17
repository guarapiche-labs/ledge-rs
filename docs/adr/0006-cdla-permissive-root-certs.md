# 0006: Allow CDLA-Permissive-2.0 for `webpki-root-certs` only

- **Status:** Accepted (2026-12-17, Gian)
- **Date:** 2026-12-17

## Context

The S3 client (`object_store` with the `aws` feature → `reqwest` → `rustls-platform-verifier`) depends on `webpki-root-certs`. That crate ships Mozilla's root certificate bundle and is licensed under [CDLA-Permissive-2.0](https://cdla.dev/permissive-2-0/), a permissive license for *data*. It is not on our allow-list (ADR 0001), so `cargo deny` fails.

## Decision

Add a crate-scoped exception in `deny.toml` for `webpki-root-certs`, allowing CDLA-Permissive-2.0. The global allow-list does not change.

## Why this is consistent with ADR 0001

- CDLA-Permissive-2.0 is permissive. It requires only that the license text be included, and puts no restrictions on results or derived works.
- It covers certificate data, not code ledge-rs links into its own logic.
- The exception is scoped to one crate, so any other CDLA dependency still fails the check.

## Alternatives

- Use platform certificates only (no bundled roots). This is fragile in containers, and it is not a choice `object_store` exposes today.
