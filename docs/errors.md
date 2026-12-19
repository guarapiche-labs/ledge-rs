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
| <a id="dirty-branch"></a>`dirty-branch` | 409 | Merge or revert into a branch with uncommitted changes | Commit or reset the destination first |
| <a id="no-changes"></a>`no-changes` | 409 | Commit with nothing to commit | Nothing to do |
| <a id="nothing-to-merge"></a>`nothing-to-merge` | 409 | The destination already contains the source | Nothing to do |
| <a id="branch-protected"></a>`branch-protected` | 403 | Direct write, commit, reset, revert or deletion on a protected branch | Work on another branch and merge |
| <a id="forbidden"></a>`forbidden` | 403 | The caller's role is too low for this operation, e.g. `reader` writing, `writer` merging into a protected branch, or a non-global-admin managing principals or role bindings (ADR 0008) | Ask an admin for a higher role (`ledge access grant`) |
| <a id="unauthenticated"></a>`unauthenticated` | 401 | Missing or invalid credentials | Send a valid bearer token or access key |
| <a id="invalid-argument"></a>`invalid-argument` | 422 | Malformed name, path, ref, entry or request field | Fix the request |
| <a id="bad-request-body"></a>`bad-request-body` | 400 | The request body stream failed while uploading | Retry the upload |
| <a id="range-not-satisfiable"></a>`range-not-satisfiable` | 416 + `Content-Range: bytes */<size>` | A `Range` request starts at or past the end of the object (or asks for the last 0 bytes) | Read from a smaller offset |
| <a id="concurrent-update"></a>`concurrent-update` | 503 + `Retry-After` | The branch kept moving under heavy contention | Retry after `Retry-After` seconds |
| <a id="storage-error"></a>`storage-error` | 502 | The object store failed | Retry; check storage health |
