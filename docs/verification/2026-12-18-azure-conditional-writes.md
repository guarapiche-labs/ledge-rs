# Verification: Azure Blob Storage conditional writes (2026-12-18)

**Question:** do ADR 0004's guarantees (create-only writes and compare-and-swap on refs) hold on Azure Blob Storage, through `object_store`'s `PutMode`?

**Setup:**
- Azurite 3.38.0 (MIT, `npx azurite@3.38.0 azurite-blob --skipApiVersionCheck`), the Azure Blob Storage emulator, on local disk.
- Raw status codes: [`scripts/verify-conditional-writes-azure.py`](https://github.com/guarapiche-labs/ledge-rs/blob/main/scripts/verify-conditional-writes-azure.py) (`azure-storage-blob`), the Azure counterpart of the S3 script.
- Through ledge: `crates/ledge-rs-core/tests/azure.rs`, the integration suite shared with S3 (`tests/common/mod.rs`). It covers `Store::put_if_absent` and `Store::put_if_match`, alone and with 16 concurrent writers, plus the branch-flow, merge-race, staging-race and 12 MiB multipart tests. The store comes from `location::parse("az://…")`, as in the server.
- `object_store` 0.14.3 sends `If-None-Match: *` for `PutMode::Create` and `If-Match: <etag>` for `PutMode::Update` on Put Blob.

**Results (raw HTTP):**

| Check | S3 (RustFS) | Azurite |
| --- | --- | --- |
| `If-None-Match: *` on new key | 200 | 200 |
| `If-None-Match: *` on existing key | 412 | **409** (`BlobAlreadyExists`) |
| `If-Match` with current ETag | 200 | 200 |
| `If-Match` with stale ETag | 412 | 412 |
| `If-Match` on missing key | 404 | **412** |
| 32 concurrent `If-Match` from same ETag, 5 trials | 1 winner each | 1 winner, 31 rejected, every trial |
| 32 concurrent `If-None-Match` on new key, 3 trials | 1 winner each | 1 winner, every trial |

**Through ledge:** the shared suite passes on Azurite, 8 runs in a row. It also passes on RustFS.

**The two differences, and why they are harmless:**
- *409 on a failed create.* `object_store` maps it to `AlreadyExists`, which `Store::put_if_absent` already treats as "exists" (`Ok(false)`).
- *412, not 404, for a CAS on a missing key.* `Store::put_if_match` reports a conflict (`Ok(None)`) instead of an error. Its callers re-read the ref after a conflict. If the ref is gone (for example, a deleted branch), the re-read returns "not found", so the end result is the same.

**Not tested yet:** a real Azure storage account, including one with a hierarchical namespace (ADLS Gen2) and one with version-level immutability. Azurite does not emulate the hierarchical namespace, so this needs one run against a real account (a follow-up issue).

**Conclusion:** `PutMode::Create` and `PutMode::Update` are enough to abstract over S3 and Azure, which answers one of ADR 0004's open points for Azure.

**Sources:**
- Microsoft Learn, "Specifying conditional headers for Blob service operations" and "Put Blob" (REST API reference).
- Microsoft Learn, "Use the Azurite emulator for local Azure Storage development".
- `object_store` documentation for `MicrosoftAzureBuilder` and `PutMode` (docs.rs).
