# API errors

Errors from `ledge-server` are [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) `application/problem+json` documents:

```json
{ "type": "https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/errors.md#merge-conflict",
  "title": "merge-conflict", "status": 409, "detail": "merge conflict on 1 path(s): f", "paths": ["f"] }
```

`title` is the stable slug below; clients should branch on it, not on `detail`. The [OpenAPI document](api/openapi.json) (served at `/api/v1/openapi.json`) describes this as the `Problem` schema, with the slugs as an enum, and references it from every operation.

| Slug | HTTP | Meaning | What to do |
| --- | --- | --- | --- |
| <a id="not-found"></a>`not-found` | 404 | Repository, branch, tag, ref, commit, path or route does not exist. Also returned for repositories the caller has no role in, so their names don't leak (ADR 0008) | Check the name or ref, or ask an admin for access |
| <a id="object-not-found"></a>`object-not-found` | 404 | The ref exists but has no object at that path | Nothing to read |
| <a id="already-exists"></a>`already-exists` | 409 | Repository, branch or tag already exists | Pick another name |
| <a id="merge-conflict"></a>`merge-conflict` | 409 | Paths changed differently on both sides; listed in `paths` | Resolve on a branch, or merge with `strategy` `source-wins` / `dest-wins` |
| <a id="head-moved"></a>`head-moved` | 409 | A batch commit's `expected_head` no longer holds: the branch moved from `expected` to `head`, and the paths listed in `paths` changed in between (none listed with `check: "exact"`, which fails on any move). Nothing was committed ([design 0017](design/0017-expected-head.md)). CLI exit code 3; Python `HeadMovedError` (a `ConflictError`) | Re-read the branch and recompute from the new head, or commit to your own branch and merge. After a timeout, check `log` first: your first attempt may have landed |
| <a id="dirty-branch"></a>`dirty-branch` | 409 | Merge or revert into a branch with uncommitted changes | Commit or reset the destination first |
| <a id="no-changes"></a>`no-changes` | 409 | Commit with nothing to commit | Nothing to do |
| <a id="nothing-to-merge"></a>`nothing-to-merge` | 409 | The destination already contains the source | Nothing to do |
| <a id="commit-collected"></a>`commit-collected` | 410 | The commit was garbage-collected: GC deleted some of its data, so it can't be read in full, or used to create a branch or tag, reset, merge or revert ([design 0016](design/0016-collected-commits.md)). A branch whose data is all still there stays recoverable; once GC deletes any of it, the commit is gone. CLI exit code 8; Python `CommitCollectedError` (a `NotFoundError`) | Recover from a commit that still has its data, such as an older one, or restore the data from a backup |
| <a id="branch-protected"></a>`branch-protected` | 403 | Direct write, commit, reset, revert or deletion on a protected branch | Work on another branch and merge |
| <a id="forbidden"></a>`forbidden` | 403 | The caller's role is too low for this operation, e.g. `reader` writing, `writer` merging into a protected branch, or a non-global-admin managing principals or role bindings (ADR 0008) | Ask an admin for a higher role (`ledge access grant`) |
| <a id="unauthenticated"></a>`unauthenticated` | 401 | Missing or invalid credentials | Send a valid bearer token or access key |
| <a id="invalid-argument"></a>`invalid-argument` | 422 | Malformed name, path, ref, entry or request field | Fix the request |
| <a id="bad-request-body"></a>`bad-request-body` | 400 | The request body stream failed while uploading | Retry the upload |
| <a id="range-not-satisfiable"></a>`range-not-satisfiable` | 416 + `Content-Range: bytes */<size>` | A `Range` request starts at or past the end of the object (or asks for the last 0 bytes) | Read from a smaller offset |
| <a id="payload-too-large"></a>`payload-too-large` | 413 | A JSON or form body is over `LEDGE_MAX_JSON_BODY_MIB` (default 2 MiB), or an object is over `LEDGE_MAX_OBJECT_MIB` (unlimited by default). An object stopped mid-upload leaves nothing staged (design 0014) | Send smaller batches, or ask the operator to raise the limit |
| <a id="rate-limited"></a>`rate-limited` | 429 + `Retry-After` | This principal sent more than `LEDGE_RATE_LIMIT_RPS` requests per second (beyond `LEDGE_RATE_LIMIT_BURST`) to this replica, or this address failed to authenticate more than `LEDGE_AUTH_FAILURES_PER_MINUTE` times in a minute, so it is refused before its credentials are checked (design 0014). The request was not executed | Retry after `Retry-After` seconds (the Rust and Python clients will do this); fix the credentials if they are failing |
| <a id="concurrent-update"></a>`concurrent-update` | 503 + `Retry-After` | The branch kept moving under heavy contention, or the merge queue refused the merge: it was full, or the merge waited longer than its limit ([design 0019](design/0019-merge-queue.md)). Nothing changed | Retry after `Retry-After` seconds |
| <a id="storage-error"></a>`storage-error` | 502 | The object store failed | Retry; check storage health |
