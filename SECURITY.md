# Security policy

## Reporting a vulnerability

**Please don't report security problems in public issues, discussions or pull requests.**

Report them privately through GitHub's **[private vulnerability reporting](https://github.com/guarapiche-labs/ledge-rs/security/advisories/new)** (the repository's *Security* tab → *Report a vulnerability*). Include:

- what an attacker can do, and what they need first (network access to `ledge-server`, a principal with some role, write access to the bucket, …);
- the version or commit, the deployment (embedded, `ledge-server`, Helm chart) and the object store;
- steps or a test that reproduces it.

We aim to acknowledge a report within **5 working days**, and to agree a fix and disclosure date with you. Once a fix is released, we publish a GitHub security advisory that credits you, unless you'd rather stay anonymous.

## Clean-room breaches

If lakeFS source code, or a lakeFS release, reached this project, a contributor or an AI tool used for it, report it the same private way, not in a public issue. Say what was exposed, to which tool or person, and which files may be affected; do not quote the source. [CLEAN_ROOM.md](CLEAN_ROOM.md) ("If something gets through") has the full procedure.

## Supported versions

ledge-rs is pre-1.0. Security fixes go into the **latest minor release** (`0.x`) only, plus `main`.

## What counts

Anything that breaks a promise in [design 0004 (storage protection)](docs/design/0004-storage-protection.md), [ADR 0008 (RBAC)](docs/adr/0008-rbac-roles-and-scopes.md) or [ADR 0009 (signed commits)](docs/adr/0009-signed-commits.md). Examples:

- reading or writing a repository, branch or object without the required role;
- authentication bypass (OIDC tokens, access keys, Web UI sessions);
- a forged commit, principal or role binding that ledge accepts as genuine;
- a single request that exhausts memory or CPU on `ledge-server` (denial of service);
- writing outside a repository's prefix, or reading the server's own secrets;
- SQL in the Web UI that writes or reads outside the repository.

Out of scope:

- anything that needs the storage credentials of `ledge-server` itself (see the threat model in design 0004);
- denial of service by volume of requests (rate limiting is #45);
- missing hardening in a deployment that ignores [docs/securing-storage.md](docs/securing-storage.md).

## Supply chain

Release images are multi-arch, with an SBOM and SLSA provenance attached; see [docs/deploying.md](docs/deploying.md). Dependencies are restricted to permissive licenses and checked for advisories on every pull request (`cargo deny`).
