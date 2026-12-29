# Direct reads: clients fetch data from the bucket, not through the server

- **Status:** Accepted (questions answered 2026-12-29, see [Decisions](#decisions-gian-2026-12-29-42)); not implemented yet
- **Date:** 2026-12-26
- **Crates:** `ledge-rs-core` (`Store`, `location`), `ledge-rs-server` (a route, a setting, metrics), `ledge-rs-client` (transparent use), `ledge-rs-cli`, `ledge-rs-py` (options), `deploy/helm/ledge`
- **Issue:** [#42](https://github.com/guarapiche-labs/ledge-rs/issues/42). Milestone decided in [#26](https://github.com/guarapiche-labs/ledge-rs/issues/26). Builds on design [0002](0002-service.md) ("Large objects"), [0004](0004-storage-protection.md) and [0020](0020-object-store-adapter.md)

## Problem

A client of `ledge-server` gets every byte through the server. Memory stays constant, but the pods' network and CPU limit how fast everyone reads together.

Most users are expected to read straight from the bucket (Gian, #26): `pl.read_delta("ledge://…", storage_options=…)` should ask ledge *which* files make up a table at a ref, and then read them from the bucket. The server keeps deciding who may read what, and keeps creating the commits.

An embedded client (no server) already reads this way, with its own bucket credentials. This design is about clients of the server.

**Scope:** reads, for v0.2. Direct **uploads** follow in v0.3. Changing or deleting existing data objects stays with ledge alone, because branches and old commits share them.

## Design

### Asking for locations

`POST /api/v1/repos/{repo}/refs/{ref}/locations`, for a `reader`:

```json
{ "paths": ["sales/part-0.parquet", "sales/part-1.parquet"] }
```

```json
{ "commit": "9f2c…", "expires_at": 1798400000000,
  "files": [ { "path": "sales/part-0.parquet", "size": 73400320, "checksum": "…",
               "url": "https://bucket.s3…/data/7a/01j…?X-Amz-Signature=…" } ],
  "missing": ["sales/part-1.parquet"] }
```

- **Up to 1,000 paths per request.** A Delta table has many files, so one request per file would only move the bottleneck. It is one request for the rate limit.
- **The ref is resolved once,** so every file comes from the same commit. On a branch, uncommitted files are included, as in `stat`.
- **A URL allows `GET` on one data object.** Range requests work. Data objects never change, so ranges fetched at different moments always belong together. Through the server, that needs an `If-Range` check on every request.
- **Signing makes no request to the storage** on S3. On Azure it needs a user delegation key, which `object_store` fetches.
- **Storage that can't sign** (a local directory, in-memory) answers `409 direct-reads-unavailable`, as does a server where the setting is off.

**What may be signed.** Only `<repository prefix>/data/<xx>/<id>`: the entry's address is checked with the same rule as in a commit (`validate_entry`), and the key is built by the repository's own `Store`. So a crafted entry can't obtain a URL for another repository, for commits and refs, or for `_ledge-server/`.

### The Rust client uses it by itself

`RemoteRepository`'s `get`, `read_stream`, `read_range` and `get_range` choose per read. Nothing changes for callers, so everything on top benefits without a change: Python, `ledge://` for pandas and DuckDB, and the `object_store` adapter that delta-rs will use (#271).

| `direct` | Behavior |
| --- | --- |
| `auto` (default) | Direct for objects of 1 MiB or more; smaller ones through the server, which saves a round trip |
| `always` | Direct, or an error. For checking a setup |
| `never` | Through the server, as today |

**Falling back.** If the bucket can't be reached (DNS, connection, timeout) or answers `403` to a fresh URL, `auto` reads through the server, logs one warning, and stops trying for 10 minutes. A client on a network without access to the bucket keeps working.

**Reusing URLs.** For a commit id, a URL is kept until 80% of its lifetime has passed. For a branch, the ref is resolved again for each read, as today. A `403` on an older URL means that it expired: the client asks for a new one, once.

**Checking the bytes.** A whole-file read is checked against the entry's BLAKE3 checksum. A range can't be checked, and isn't today.

### Lifetime and security

A signed URL is a bearer token: whoever has it can read that object until it expires.

- **15 minutes by default** (`--direct-reads-ttl`, 1 to 60 minutes). A download that has started may finish after that.
- **Never longer than the credentials that signed it.** With workload identity these are temporary, and S3 then refuses the URL when the session ends. The client's retry covers it.
- **Removing someone's access takes effect within that lifetime,** not at once.
- **URLs are secrets.** Neither the server nor the client logs them or puts them in an error message. Responses carry `Cache-Control: no-store`.
- **The audit log** gets the request with the ref, the commit, the number of files and their first paths (`audit.maxPaths`). It shows who *could* read a file. That someone *did* is only in the bucket's own access log, under ledge's identity.
- **The storage stays closed.** Requests are signed by ledge's identity, so the bucket policy of [securing-storage.md](../securing-storage.md) keeps working. A policy that only admits certain networks also applies to these URLs: clients outside them fall back.

**Azure needs one more permission.** A user delegation key belongs to the storage **account**. ledge's role on its container isn't enough: it also needs `Storage Blob Delegator` on the account. Without it, signing fails and the server answers `direct-reads-unavailable`.

### Settings and metrics

- `--direct-reads` / `LEDGE_DIRECT_READS`, chart value `directReads.enabled`, **on by default** (decision 2), and `directReads.ttlMinutes`.
- `ledge_direct_read_urls_total{repo}`, and `ledge_direct_reads_unavailable_total{reason}`.

### Polars, DuckDB and other engines

- **`deltalake`** reads through the client above, once #271 exists.
- **Polars** takes the file list from delta-rs and reads the files itself. It doesn't know `ledge://`, so `pl.read_delta` needs a change in Polars: turn the paths into the URLs from this route. It already reads `https://` files.
- **The S3 gateway (#53)** is the other way, for engines we can't change. It can redirect to the same signed URLs.

### Failure modes

| Case | What happens |
| --- | --- |
| The data was collected by `gc` | The bucket answers 404. The client asks the server, which answers `commit-collected` |
| The client's clock is wrong | No effect: the server signs, and S3 checks |
| The branch moves during a long read | No effect: a URL names an immutable object |
| Thousands of files | Batches of 1,000, asked for as they are needed, so URLs don't expire in a queue |

### Tests

- RustFS and Azurite in CI: signed reads, whole and by range, with an expired URL and a fresh one.
- The conformance suite with `always`, `auto` and `never`: the same answers.
- Fallback: a bucket address that refuses connections, and one that answers `403`.
- No URL or signature in the server's logs, the audit log or error messages.
- An entry with a crafted address gets no URL.
- `tests/access.rs`: the route needs `reader` on that repository.

## Alternatives considered

- **Redirect the existing download** (`307` to a signed URL). Simple for browsers and `curl`, but one request per file, and some HTTP clients send the `Authorization` header along, which S3 refuses. It can be added later for downloads in the UI.
- **Hand out temporary bucket credentials** for a prefix (AWS STS). One request for a whole table, and engines could use them directly. But a prefix covers a whole repository's data: every branch, and every deleted file. It also differs per cloud.
- **Leave it to embedded clients.** They read directly today, but without the server's roles and audit log.

## Decisions (Gian, 2026-12-29, #42)

1. **Clients may also read with their own bucket credentials,** as a separate setting that is **off** by default. The route then returns the object's plain address (`s3://bucket/…`) for clients that ask for it.
   - It gives no expiry, and the engine's own S3 reader at full speed.
   - ledge neither controls nor records those reads, and a user with bucket access can read everything in the repository, whatever ledge says. It relaxes design 0004's rule that only ledge's identity touches the storage, so the setting's documentation must say so.
2. **Signed links are on by default,** since direct reads are the expected way to read, and clients fall back by themselves.
3. **A link lasts 15 minutes by default.**

## Sources

No lakeFS material is involved.

| Source | Accessed | What it informed |
| --- | --- | --- |
| Gian's decision in #26 and #42 | 2026-12-26 | Direct reads as the main way to read; v0.2 |
| [Amazon S3: presigned URLs](https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-presigned-url.html) | 2026-12-26 | Bearer semantics; lifetime bound to the signing credentials; downloads that outlive the URL |
| [Azure: user delegation SAS](https://learn.microsoft.com/en-us/rest/api/storageservices/create-user-delegation-sas) | 2026-12-26 | The permission must be scoped to the account; `Storage Blob Delegator` |
| `object_store` 0.14.3 (`signer.rs`, `aws/mod.rs`, `azure/mod.rs`) | 2026-12-26 | One `Signer` trait for S3, Azure and Google Cloud |
| Polars 2.2.0 (`polars/io/delta/_dataset.py`) | 2026-12-26 | Polars reads a Delta table's files itself |
| Designs 0002, 0004, 0014, 0016, 0020; `crates/ledge-rs-client/src/remote/repo.rs` | 2026-12-26 | The options considered in October, the storage rule, limits, today's read path |

- [x] I did not consult lakeFS source code (any version) for this design.
