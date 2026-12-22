# Verification: S3 conditional writes (2026-12-17)

**Question:** can branch refs live in object storage, with atomic compare-and-swap?

**Setup:**
- RustFS 1.0.7, `rustfs-linux-x86_64-musl-v1.0.7.zip` from the GitHub release, single node on local disk.
- boto3 latest, run with [`scripts/verify-conditional-writes.py`](https://github.com/guarapiche-labs/ledge-rs/blob/main/scripts/verify-conditional-writes.py).

**Results:**

| Check | Expected (AWS docs) | RustFS |
| --- | --- | --- |
| `If-None-Match: *` on new key | 200 | 200 |
| `If-None-Match: *` on existing key | 412 | 412 |
| `If-Match` with current ETag | 200 | 200 |
| `If-Match` with stale ETag | 412 | 412 |
| `If-Match` on missing key | 404 | 404 |
| 32 concurrent `If-Match` from same ETag, 5 trials | 1 winner each | 1 winner, 31 rejected, every trial |
| 32 concurrent `If-None-Match` on new key, 3 trials | 1 winner each | 1 winner, 31 rejected, every trial |

**Not tested yet:** AWS S3 itself (the behavior is documented by AWS but was not exercised here), multipart uploads with conditions, and other providers (GCS, Azure).

**MinIO:** not tested. Its community binaries are no longer distributed; see ADR 0005.
