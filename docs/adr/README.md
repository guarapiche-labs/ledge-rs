# Architecture decision records

**ADRs vs design notes.** An ADR records **one decision as it was made**: the context at the time, the choice, the alternatives and the consequences. Its original body is immutable once accepted. A [design note](../design/README.md) describes **how a topic works now** and is kept up to date as the project changes. Write an ADR when a choice needs to be pinned down and explained (licenses, security trade-offs, roles, storage format contracts); keep the evolving detail in the design note.

## Revisiting an accepted decision (3-tier rule)

Never overwrite an accepted ADR's body or reset its `Accepted (...)` status back to `Proposed` (doing so erases when the original invariant took effect):

1. **Implementation evolution** *(the decision holds; only mechanics change)*: update the living [design note](../design/README.md) (`docs/design/NNNN-*.md`), not `docs/adr/`.
2. **Tightening / clarification** *(same choice, pinning an edge case or invariant)*: keep the accepted ADR's original text and status untouched, and append `## Amendment (YYYY-MM-DD, Proposed): <short title>` at the bottom. On approval, automation turns `Proposed` into `approver; #PR`.
3. **Reversal or new cross-cutting commitment** *(overturning a choice, or introducing a major new contract)*: write a new ADR `NNNN+1` (`- **Status:** Proposed`), adding `- **Supersedes:** [MMMM](MMMM-old.md)` when it replaces an earlier ADR. On approval, automation marks `NNNN+1` `Accepted` and updates `MMMM` (and its row below) to `Superseded by [NNNN+1](...)`.

## Numbering and automated acceptance

One file per decision: `NNNN-short-title.md`, numbered in order and never renumbered. Status is one of **Proposed**, **Accepted**, **Superseded by NNNN** or **Rejected**.

Write new ADRs as `- **Status:** Proposed`, with a matching `Proposed` row below. **Don't mark them accepted by hand:** when an approver (repository variable `ADR_APPROVERS`, default `gfvioli`) approves or directly merges the pull request, the [ADR status workflow](https://github.com/guarapiche-labs/ledge-rs/blob/main/.github/workflows/adr-accept.yml) changes `Proposed` to `Accepted (date, approver; #PR)`, updates this table, and commits a GitHub-signed commit via GraphQL. The workflow labels every pull request that changes an ADR `adr`; approvals of unlabelled pull requests don't start it.

| # | Decision | Status |
| --- | --- | --- |
| [0001](0001-dual-license.md) | Dual license MIT OR Apache-2.0, DCO, no CLA | Accepted |
| [0002](0002-clean-room-wall.md) | Clean-room wall enforced by tooling | Accepted |
| [0003](0003-naming.md) | `ledge-rs-*` naming | Accepted |
| [0004](0004-metadata-in-object-storage.md) | Refs and metadata in object storage via conditional writes | Accepted |
| [0005](0005-test-object-store.md) | RustFS instead of MinIO for tests and the demo | Accepted |
| [0006](0006-cdla-permissive-root-certs.md) | CDLA-Permissive-2.0 for `webpki-root-certs` only | Accepted |
| [0007](0007-rsa-advisory-for-jwt-verification.md) | Accept RUSTSEC-2023-0071 for JWT verification only | Accepted |
| [0008](0008-rbac-roles-and-scopes.md) | Authorization: four fixed roles, bound at global or repository scope | Accepted |
| [0009](0009-signed-commits.md) | Signed commits: Ed25519 signatures inside the commit, keys outside storage | Accepted |
| [0010](0010-storage-format-v1.md) | Storage format `FORMAT = 1` contract and backward-compatibility policy | Accepted |
