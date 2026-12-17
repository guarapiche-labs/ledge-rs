# 0004: Refs and metadata in object storage via conditional writes

- **Status:** Accepted (2026-12-17, Gian). Design: [design note 0001](../design/0001-core-data-model.md); evidence: [findings](../verification/2026-12-17-core-prototype.md).
- **Date:** 2026-12-17

## Context

Versioning needs one atomic primitive: move a branch ref from commit A to commit B **only if** it still points at A (compare-and-swap). Without it, two concurrent merges could silently overwrite each other. lakeFS keeps this metadata in a key-value database (PostgreSQL, DynamoDB, ...), according to its [architecture docs](https://docs.lakefs.io/concepts/architecture/). An alternative is to use the object store's own conditional writes, so there is no database to run.

## Evidence

- **AWS S3** documents conditional writes on `PutObject`, `CopyObject` and `CompleteMultipartUpload` ([AWS docs](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html)):
  - `If-None-Match: *` creates only if the key is absent, otherwise returns 412.
  - `If-Match: <etag>` replaces only if the ETag matches, returns 412 if it differs and 404 if the key is missing.
  - Concurrent conditional writes: "the first write operation to finish succeeds", and later ones get 412. A 409 is possible during concurrent deletes, and the request can be retried.
- **RustFS 1.0.7** matches this behavior, including races where 32 concurrent writers produced exactly one winner in every trial. See [verification record](../verification/2026-12-17-conditional-writes.md).

## Decision

- Content-addressed, immutable objects (commits, trees and metadata ranges) are written with `If-None-Match: *`.
- A **small number of mutable ref objects** (branch heads) are updated with `If-Match` compare-and-swap. A 412 or 409 means "someone else moved the branch": re-read, re-plan, retry.
- Put this behind a `MetadataStore`-style trait, so a SQL or key-value backend can be added later without changing the core.

## Open points for the design note

- Hot-branch contention: how many concurrent merges into `main` per second CAS can sustain, and the retry and backoff strategy.
- Every ref write must carry a unique payload (commit id plus nonce), so the ETag changes even when the content would otherwise repeat.
- Support across other stores: GCS has generation preconditions and Azure has ETag `If-Match`. Is the `object_store` crate's `PutMode::Create`/`PutMode::Update` enough to abstract over all of them?
- Uncommitted (staging) writes: one object per write, or a write-ahead log per branch?
