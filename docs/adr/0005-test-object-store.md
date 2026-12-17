# 0005: RustFS instead of MinIO for tests and the demo

- **Status:** Accepted (2026-12-17, Gian)
- **Date:** 2026-12-17

## Context

The scope planned MinIO in docker-compose for the demo and CI. As of 2026-12-17, the `minio/minio` GitHub repository is **archived**, its README says the community edition is "distributed as source code only", and `dl.min.io` returns `410 Gone` for the server binary.

## Decision

Use **[RustFS](https://github.com/rustfs/rustfs)** (Apache-2.0, written in Rust, S3-compatible, actively released) as the local and CI object store. It passed the conditional-write checks ADR 0004 depends on.

Keep the code store-agnostic, and also test against AWS S3 before any release. SeaweedFS (Apache-2.0) is the fallback if RustFS falls short.

## Consequences

- The demo stack is permissive end to end, which matches the project's purpose.
- RustFS is younger than MinIO, so S3 edge cases may differ. The S3 gateway milestone should include a conformance check against AWS itself.
