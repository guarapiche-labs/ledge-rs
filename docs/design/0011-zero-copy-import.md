# Zero-copy import: register existing objects as a commit

- **Status:** Draft, for review (no code yet)
- **Date:** 2026-12-19
- **Crates:** `ledge-rs-core` (entries, reads, GC, fsck), `ledge-rs-server`, `ledge-rs-cli`, `ledge-rs-py`

## Problem

Teams adopting ledge already have their data in buckets: terabytes, millions of objects. Copying all of it into ledge's `data/` area before the first commit costs time, egress and double storage, and it blocks adoption (#100). What they need instead is to **register** the existing objects: one commit whose entries point at the objects where they already are, without reading or copying the bytes.

Today every entry's address is a key in the repository's own `data/` area (`data/<xx>/<id>`). `put_entry` and `commit_changes` refuse anything else. That rule is what makes garbage collection, `fsck` and storage protection (design 0004) simple, so external entries have to be added without weakening any of them.

## Design

### 1. Import sources: an admin decides what may be referenced

An entry must never point at an arbitrary URL supplied by a caller. ledge's identity can usually read more than any single user may: other teams' buckets, other tenants' prefixes. Free-form external addresses would let a `writer` commit a pointer to someone else's data and then read it through ledge (a confused deputy).

So external objects come only from **import sources** that an admin registers per repository, in its settings:

```json
"sources": {
  "raw-events": {"location": "s3://events-landing/v2/", "versioned": true},
  "legacy":     {"location": "az://archive/legacy/"}
}
```

- Registering, changing or removing a source is **`admin`** (repository settings, like branch protection; ADR 0008).
- Importing from a registered source is **`writer`** on the target branch (**`maintainer`** if the branch is protected), like any other write.
- A source location is a prefix. Keys are always resolved **under** it: `..` segments and absolute keys are refused.
- ledge's identity needs **read** access to the source (IAM, or an RBAC assignment on Azure). It needs no write or delete access, and should not get any.

### 2. Address format

External entries use a reserved address form, distinct from `data/`:

```text
ext/<source>/<key relative to the source location>
```

The source *name* is stored, not its location, so a bucket can be moved (re-point the source) without rewriting history. `validate_entry` accepts `ext/<registered source>/<key>` only through the import path. `put_entry` and `commit_changes` keep refusing it, so ordinary writes can't forge external entries.

### 3. Pinning: external objects are mutable

ledge's own data objects are written once and never modified. External objects can be overwritten after the import, silently changing what a commit contains. Each imported entry therefore records what it saw, and reads check it:

| Source | Recorded | Reads |
| --- | --- | --- |
| **Versioned** bucket (S3 versioning, Azure blob versioning): recommended | the **version id**, plus size and ETag | read *that version*: the commit is immutable even if the key is overwritten or deleted (as long as the version is retained) |
| Unversioned | size and **ETag** | conditional read (`If-Match: <etag>`); if the object changed, the read fails with a clear "external object changed since import" error instead of returning different bytes |

The entry's `checksum` holds what the import knows, with an explicit scheme: `etag:<etag>` or `s3v:<version>/<etag>`. ETags aren't content hashes for multipart uploads, so they are **not** comparable with ledge's BLAKE3 checksums. An imported object and the same bytes uploaded through ledge diff as "changed". That's honest, and it is rare. `ledge import --hash` reads every object once (it still doesn't copy) and records BLAKE3, for teams that want content identity. Size, content type and user metadata come from the listing or `HEAD`; `mtime` is the object's last-modified time.

### 4. Commit construction: no staging records

A naive import stages one record per object and commits, which means millions of small writes. Instead, an import **builds the tree directly**: list the source prefix (keys come back sorted), map each key to its entry, and feed the sorted stream into `Trees::apply` against the branch's head tree, in bounded chunks. Then commit, with the normal compare-and-swap on the branch ref.

- **One commit per import**, with metadata (`import.source`, `import.prefix`, `import.objects`, `import.bytes`). Retrying is idempotent: a re-import of unchanged objects produces identical entries, so a retry after a ref conflict is cheap.
- **The branch must be clean** (no uncommitted changes), so the commit contains only the import. It must also be unprotected, or the caller is `maintainer`. Importing into a fresh branch and merging it is the recommended flow, so the import can be reviewed like any other change.
- **The destination** path prefix is chosen by the caller (`--to <branch>:<path>`). Existing entries under it are replaced, or the import is refused without `--replace`.

### 5. Reads

`get`, `read_stream` and the server's object endpoint resolve an address:
- `data/…` goes to the repository's store, as today;
- `ext/<source>/<key>` goes to an `object_store` client for the source location, built once per source, with the same credential mechanism as the main store (workload identity, environment). The read uses the recorded version, or `If-Match` with the recorded ETag.

Presigned reads (#42), once they exist, presign the external object (with its version id) the same way.

### 6. Garbage collection and fsck

- **GC never deletes outside `data/`.** It lists `data/` to find candidates, so external objects are never candidates. That stays true by construction. A test asserts it (a repository with imported entries and no other data: GC deletes nothing, and the source is untouched), and the delete path also refuses any key outside `data/` as a second line of defence.
- **fsck** checks external entries with a `HEAD` per object (presence and ETag/version), reported as a separate problem kind (`external-missing`, `external-changed`). `--verify-data` re-hashes only entries that have a BLAKE3 checksum. It can be sampled like data checks.

### 7. Storage protection implications

Design 0004's guarantees (only ledge can write its prefix; Object Lock on write-once areas) **don't extend to source buckets**: whoever can write there can change or delete imported data. The docs will say so plainly and recommend, in order:
1. versioned sources with a retention period (deleted or overwritten objects stay readable by version);
2. read-only access for everyone except the producer, and **no** write access for ledge;
3. **materializing** important imports later: `ledge materialize <branch>[:<path>]` copies external objects into `data/` and commits the address change. Content and identity don't change (the identity is checksum, size, type and metadata; with `--hash`, it equals a normal upload's). Materializing is a follow-up, not part of the first version.

### 8. Surfaces

- **CLI:** `ledge import <source>[/<prefix>] --to <branch>:<path> [--hash] [--replace] [-m message]`, printing the object count, bytes and commit id; `ledge sources list|add|remove` (admin).
- **API:** Large imports (hundreds of thousands to millions of objects, especially with `--hash`) run longer than standard 60 s Ingress and reverse-proxy timeouts allow. The HTTP surface therefore avoids long synchronous `POST` calls:
  - Small imports (up to a strict synchronous ceiling, e.g. 10,000 objects without `--hash`) may complete inline, or every server-side import runs as an **asynchronous import job** (`POST /repos/{repo}/branches/{branch}/imports` → `202 Accepted` `{job_id}`, polled via `GET .../imports/{job_id}` until `completed` with `{commit}` or `failed`), while embedded CLI runs execute directly in-process with progress output.
- **Python:** `repo.import_objects(branch, source, prefix="", path="", *, hash=False, replace=False, message=None)`.

### 9. Pre-implementation verification requirement

Before writing the core import path, run a standalone verification script (analogous to `scripts/verify-conditional-writes.py` for ADR 0004) against RustFS and Azurite confirming `object_store::GetOptions { version: ... }` and version-ID extraction from `head` / `get` metadata (`DR-02` in [architecture-review-2026-12.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/architecture-review-2026-12.md)).

## Alternatives considered

- **Arbitrary external URLs in entries:** the simplest option, but a confused-deputy hole (section 1), and history would hard-code bucket locations.
- **Copy on import** (an "import" that is just a fast parallel upload): correct and simple, but it is exactly the cost the issue wants to avoid. It stays available as `ledge put` / `commit_files`.
- **Symlink-style entries resolved at read time without pinning:** commits would silently change when the source changes, which breaks what a commit means.
- **Staging records per object:** works with today's code, but millions of small writes, and staging compaction (#39) doesn't exist yet.

## Open questions (for Gian)

1. **Registered sources only (recommended), or also ad-hoc URLs for admins?**
2. **Require versioned sources?** Recommended: allow unversioned with ETag checks, but warn on import and in `fsck`.
3. **Large imports:** cap and synchronous in v1, or a background job API from the start?
4. **Milestone:** the issue is in v0.2. Should `materialize` come with it, or later?

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| AWS S3 user guide: object versioning, ETags and conditional requests (`If-Match`), <https://docs.aws.amazon.com/AmazonS3/latest/userguide/> | not re-read for this draft (well-known platform behavior); to be checked page by page before implementation | Pinning by version id; ETags aren't content hashes for multipart uploads; conditional reads |
| Azure Blob Storage docs: blob versioning and conditional headers, <https://learn.microsoft.com/azure/storage/blobs/> | as above | The same on Azure |

Everything else (sources, address format, pinning, tree construction, GC and fsck rules) is our own design on top of designs 0001, 0004 and 0006. lakeFS documents a similar feature publicly; it was **not** consulted for this design.

- [x] I did not consult lakeFS source code (any version) for this design.
