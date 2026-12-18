# Architecture decision records

**ADRs vs design notes.** An ADR records **one decision as it was made**: the context at the time, the choice, the alternatives and the consequences. It is immutable once accepted; a later change of mind is a new ADR that supersedes it. A [design note](../design/README.md) describes **how a topic works now** and is kept up to date as the project changes. Write an ADR when a choice needs to be pinned down and explained (licenses, security trade-offs, roles); keep the evolving detail in the design note.

One file per decision: `NNNN-short-title.md`, numbered in order and never renumbered. Status is one of **Proposed**, **Accepted**, **Superseded by NNNN** or **Rejected**. To change an accepted decision, write a new ADR that supersedes it.

Write new ADRs as `- **Status:** Proposed`, with a matching `Proposed` row below. **Don't mark them accepted by hand:** when an approver (repository variable `ADR_APPROVERS`, default `gfvioli`) approves the pull request, the [ADR status workflow](../../.github/workflows/adr-accept.yml) changes the status to `Accepted (date, approver; #PR)`, updates this table and pushes the commit to the PR. If the PR is merged first, the same commit lands on `main`.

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
| [0009](0009-signed-commits.md) | Signed commits: Ed25519 signatures inside the commit, keys outside storage | Proposed |
