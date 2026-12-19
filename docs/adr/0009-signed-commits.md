# 0009: Signed commits: Ed25519 signatures inside the commit, keys outside storage

- **Status:** Accepted (2026-12-19, gfvioli; #157)
- **Date:** 2026-12-18
- **Issue:** [#31](https://github.com/guarapiche-labs/ledge-rs/issues/31) (epic [#73](https://github.com/guarapiche-labs/ledge-rs/issues/73)); context: [design 0004, layer 4](../design/0004-storage-protection.md)

## Context

Only ledge's identity can reach storage (design 0004), so a commit's `committer` and `author` are the only record of who did what. Commits are content-addressed, but that only protects them against *changes*. Anyone who can write the bucket can create a new, internally consistent commit with any author, point a branch at it, and `fsck` (design 0007) will find nothing wrong. ledge-server therefore has to vouch for the commits it creates, with a secret that storage never sees.

Constraints:
- Commit ids are BLAKE3 hashes of the stored bytes, so existing (unsigned) commits must keep their ids.
- The key must live outside the bucket: a Kubernetes Secret now, a cloud KMS later.
- Verification must work offline (fsck, clients) with public keys only.
- No new license families. `ed25519-dalek` (BSD-3-Clause) is already in the dependency tree, through JWT verification.

## Decision

1. **Algorithm: Ed25519** (RFC 8032) through `ed25519-dalek`. Signatures are small (64 bytes) and deterministic, keys are 32 bytes, and verification is fast enough to check whole histories.
2. **The signature is a field of the commit**, so it is covered by the commit id:
   ```json
   "signature": {"alg": "ed25519", "key": "<key id>", "sig": "<base64url, no padding>"}
   ```
   The signed message is `ledge-commit-v1\n` followed by the commit's JSON **without** the `signature` field, exactly as ledge serializes it. The prefix separates commit signatures from any other future use of the key. Verifiers re-serialize the decoded commit. `fsck` also checks that the stored bytes are exactly that canonical form, so nothing outside the signed fields can hide in a commit. Unsigned commits omit the field, so their bytes and ids are unchanged.
3. **Key id:** the first 16 hex characters of BLAKE3 over the 32-byte public key. It only selects among trusted keys; trust comes from configuration, never from the commit.
4. **Keys and trust live outside storage:**
   - The server signs with the private key in `LEDGE_SIGNING_KEY_FILE`, a PKCS#8 PEM file (`openssl genpkey -algorithm ed25519`) mounted from a Secret. Without it, commits are unsigned, as today.
   - Trusted public keys are the server's own plus `LEDGE_TRUSTED_KEYS_FILE` (PEM public keys, for rotation: old keys stay trusted for old commits). They are published at `GET /api/v1/signing-keys`, for clients and offline checks.
5. **Verification rules.** `ledge verify` and the API's `verify` apply them, and `fsck` (design 0007) applies the same rules once both have landed:
   - `signature-invalid`: the signature doesn't verify, or names an untrusted key, when trusted keys are configured.
   - `commit-unsigned`: an unsigned commit that has a **signed ancestor**. Once a repository's history is signed, every later commit must be. A forger without the key can't produce one, so a forged commit on top of signed history is detected even without any keys. Rewriting the whole history unsigned also changes the refs, which is #108.
6. **Every commit the server creates is signed** (commit, batch commit, merge, revert, repository creation). Embedded writers (CLI or Python directly on storage) sign only if they are given the key. With signing on, all writes are meant to go through the server; that is design 0004's principle.

## Alternatives considered

- **Sign the commit id and store the signature next to the commit.** That needs a second object per commit, which can be deleted without trace. A signature inside the commit is part of the id.
- **ECDSA P-256 now, because AWS KMS and Azure Key Vault support it.** The field carries `alg`, so a KMS-backed `ecdsa-p256` signer can be added later without changing the format. Ed25519 is simpler and harder to misuse (no nonce) for the Secret-based v1.
- **OpenPGP or SSH signatures (as in git).** Much larger dependencies, and the git ecosystem compatibility gives ledge nothing.
- **A MAC (shared secret) instead of signatures.** Every verifier would need the secret, which defeats offline and client verification.

## Consequences

- An attacker with write access to the bucket but not to the key can no longer extend signed history unnoticed. They can still **delete** objects or **move refs** to older signed commits; fsck (missing objects) and #108 (ref moves) cover those.
- Losing the key doesn't break anything already stored: commits stay readable and verifiable with the public key. Leaking it lets an attacker sign. Rotate it: put the new key in `LEDGE_SIGNING_KEY_FILE` and the old public key in `LEDGE_TRUSTED_KEYS_FILE`.
- Enabling signing on an existing repository is safe: older commits are unsigned ancestors, which the rule allows.
- Writers that bypass the server must hold the key, or stop writing once history is signed.

## Amendment (2026-12-19, gfvioli; #163): Canonical author normalization and client deserialization

Because verification re-serializes the decoded `Commit` without `signature` via `serde_json` ([#145](https://github.com/guarapiche-labs/ledge-rs/issues/145), implemented in [#161](https://github.com/guarapiche-labs/ledge-rs/pull/161)):

1. **Canonical `author` normalization at creation:** Whenever a commit is created with `author.as_deref() == Some(committer.as_str())`, core normalizes `author` to `None` before signing and storing the commit. Stored JSON and decoded structs therefore agree everywhere without client-side field stripping.
2. **Exact client deserialization:** HTTP clients (`ledge-rs-client`) deserialize `Commit` fields directly with `serde` rather than reconstructing `Commit` with fallback defaults or post-hoc `author` filtering, ensuring client-side `verify_signatures` hashes the exact bytes signed by the server.
3. **Frozen byte vectors:** `Commit` field declaration order, `skip_serializing_if` predicates, and JSON string-escaping behavior for `format: 1` are pinned by golden byte-for-byte test vectors in `ledge-rs-core`. Any future incompatible change to commit serialization requires bumping `format` ([ADR 0010](0010-storage-format-v1.md)).
