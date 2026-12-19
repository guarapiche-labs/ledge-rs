# 0007: Accept RUSTSEC-2023-0071 (`rsa`) for JWT signature verification

- **Status:** Accepted (2026-12-17, Gian)
- **Date:** 2026-12-17

## Context

OIDC tokens are verified with `jsonwebtoken` (pure-Rust backend `rust_crypto`), which uses the `rsa` crate for RS256/RS384/RS512 and PS* signatures. `cargo deny` reports [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071) ("Marvin attack"): non-constant-time arithmetic can leak a **private** key through timing when an attacker can observe many RSA **decryption or signing** operations. No patched release exists yet.

## Decision

Ignore the advisory, scoped to that ID in `deny.toml`, with this ADR as the reason, because:
- `ledge-server` holds **no RSA private keys**. It only *verifies* signatures with the identity provider's *public* keys. Verification is a public-key operation and leaks nothing secret.
- The only private-key use is in tests (signing test tokens), never in a deployed service.

## Alternatives

- **`aws_lc_rs` backend** (AWS-LC, constant-time). It needs a C toolchain in every build, and its licensing includes OpenSSL-licensed code that is not on our allow-list (ADR 0001), so it would need a license ADR of its own.
- **Only accept EC/EdDSA tokens** (ES256, EdDSA). That would reject the most common IdP setups (RS256), including Kubernetes service-account tokens on many clusters.

## Consequences

- Re-evaluate when `rsa` ships a constant-time release, or if the server ever needs RSA private keys (e.g. to sign its own tokens). Remove the ignore then.
- Any *other* advisory still fails CI.

## Amendment (2026-12-20, Proposed): Ignore removed with `rsa` 0.10

`jsonwebtoken` 12 now resolves to `rsa` 0.10, which does its big-integer arithmetic with the constant-time `crypto-bigint` crate. `cargo deny check` reports that no crate in the dependency graph matches RUSTSEC-2023-0071 any more. As this ADR's consequences require, the ignore entry is removed from `deny.toml` ([#142](https://github.com/guarapiche-labs/ledge-rs/pull/142)). Any future match of this advisory fails CI again.
