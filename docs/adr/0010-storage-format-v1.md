# 0010: Storage format `FORMAT = 1` contract and backward-compatibility policy

- **Status:** Accepted (2026-12-19, gfvioli; #157)
- **Date:** 2026-12-19
- **Issue:** [#154](https://github.com/guarapiche-labs/ledge-rs/issues/154); context: [design 0001](../design/0001-core-data-model.md), [December 2026 architectural review](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/architecture-review-2026-12.md)

## Context

Everything a ledge repository stores lives directly in object storage (`_ledge/` and `data/`), with `format: 1` recorded in `_ledge/repo.json` and in every commit. Before `v0.1.0` goes public, changes to JSON schemas or the binary Prolly-tree encoding (`"LDT1"`) were free. Once `v0.1.0` ships publicly, teams will store real data and signed history in `FORMAT = 1` repositories; an accidental change to field order, hashing, or binary encoding would silently corrupt existing lakes or invalidate historical commit signatures ([ADR 0009](0009-signed-commits.md)).

At the same time, not every prefix in object storage is durable user history: uncommitted staging tokens, GC bookkeeping, and server caches are operational state that must remain free to evolve (for example, staging compaction [#39](https://github.com/guarapiche-labs/ledge-rs/issues/39) or node GC [#37](https://github.com/guarapiche-labs/ledge-rs/issues/37)).

## Decision

Starting with release **`v0.1.0`**, `FORMAT = 1` is frozen under the following rules:

### 1. Frozen durable repository contract (`FORMAT = 1`)

Every `v0.x` and `v1.x` release of `ledge-rs` must continue to read, verify (`fsck`, `verify`), diff, and write `FORMAT = 1` repositories without breaking existing committed data:

| Key / Payload | Contract |
| --- | --- |
| `_ledge/repo.json` | JSON `RepoConfig` (`format = 1`, `default_branch`, fixed `tree` chunking parameters, `created_ms`, `protected_branches`). Unknown optional fields added later must carry `#[serde(default, skip_serializing_if = ...)]` so older repositories decode unchanged. |
| `_ledge/commits/<xx>/<id>` | JSON `Commit`, `id = BLAKE3(stored_bytes)`. Existing field names, field declaration order, `skip_serializing_if` predicates, and `ledge-commit-v1\n` canonical signature input ([ADR 0009](0009-signed-commits.md)) are immutable for `format = 1`. |
| `_ledge/nodes/<id>` | Binary Prolly-tree node (`"LDT1"` magic, level byte, LEB128 varints, `Entry` wire encoding, level-salted BLAKE3 chunk boundaries), `id = BLAKE3(stored_bytes)`. Immutable for `format = 1`. |
| `_ledge/refs/branches/<name>` & `_ledge/refs/tags/<name>` | JSON `BranchState` and `TagState`. Additive optional fields must default cleanly when absent. |
| `data/<xx>/<ulid>` | Immutable raw object bytes addressed by `Entry.address`. |

### 2. Operational and server-scoped prefixes (evolvable with clean upgrade semantics)

- **Repository operational state** (`_ledge/staging/<token>/...`, `_ledge/gc/dead-tokens.json`): internal to active uncommitted work and GC runs. A minor release may add new operational prefixes (for example compacted staging trees) provided clean branches upgrade seamlessly and existing staged records are either read or drained cleanly.
- **Server state** (`_ledge-server/principals/...`, `_ledge-server/access/bindings.json`, `_ledge/audit/...`): governed by `ledge-server` upgrade notes, backward-compatible across patch/minor upgrades via `#[serde(default)]`.

### 3. When `format = 2` is required

Any change that alters Prolly-tree boundary hashing, `"LDT1"` binary node layout, `Entry::identity` digest calculation, or `Commit` canonical serialization in a way that older `FORMAT = 1` readers cannot decode or verify **must** introduce `format = 2` (guarded by an ADR of its own), keep a `FORMAT = 1` read/verification path (or an explicit `ledge migrate` command), and never silently rewrite `FORMAT = 1` commit IDs.

### 4. Enforcement

A checked-in golden `FORMAT = 1` repository fixture (covering branches, tags, multi-level Prolly nodes, merges, metadata, and signed commits) is tested in CI on every push (`#154`). Any change that breaks opening, reading, diffing, running `fsck`, or verifying signatures on the golden fixture fails CI.

## Alternatives considered

- **Keep the storage format unstable through `0.x` until `1.0.0`.** Simpler for developers, but unusable for early adopters: nobody puts real datasets into a version-control system whose upgrades abandon prior commits.
- **Freeze `_ledge/staging/` and `_ledge/gc/` alongside committed history.** Too restrictive: upcoming `v0.2` scalability work (staging compaction `#39`, node GC `#37`) needs freedom to evolve transient staging/GC structures without forcing a repository format migration.

## Consequences

- Format-affecting fixes (`#145` canonical commit deserialization and golden signature vectors) must land **before** `v0.1.0` is tagged.
- New features on `FORMAT = 1` (such as zero-copy external entries `#100` using `ext/<source>/<key>` addresses) must either fit existing `Entry` fields backward-compatibly or opt repositories into a capability flag / format bump explicitly.
