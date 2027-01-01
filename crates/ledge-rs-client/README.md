# ledge-rs-client

HTTP client for [`ledge-server`](https://github.com/guarapiche-labs/ledge-rs). `RemoteRepository` implements `ledge_rs_core::Repo`, the same trait as the embedded `ledge_rs_core::Repository`. Code written against `Arc<dyn Repo>` therefore runs unchanged in-process (straight on the bucket) or through a server (with its authentication, roles and audit).

```toml
[dependencies]
ledge-rs-client = "0.1"
ledge-rs-core = "0.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

## Connect

```rust,no_run
use ledge_rs_client::{Client, Credentials};

# async fn run() -> ledge_rs_core::Result<()> {
// LEDGE_TOKEN, LEDGE_TOKEN_FILE, or LEDGE_ACCESS_KEY_ID + LEDGE_SECRET_ACCESS_KEY.
let client = Client::new("https://ledge.example.com", Credentials::from_env())?;
// Or explicitly: Credentials::AccessKey { access_key_id, secret }, Credentials::Bearer(token),
// Credentials::BearerFile(path) (re-read on every request, for Kubernetes projected tokens).
println!("{:?}", client.whoami().await?);
let repo = client.repo("sales").await?; // or client.create_repo("sales", "main")
# Ok(()) }
```

## A pipeline run, from branch to merge

Written against `dyn Repo`, so it works with either backend:

```rust,no_run
use std::collections::BTreeMap;

use bytes::Bytes;
use ledge_rs_core::{MergeOptions, ObjectOptions, Repo, Result};

async fn publish(repo: &dyn Repo, run: &str) -> Result<()> {
    repo.create_branch(run, "main").await?;
    let csv = ObjectOptions { content_type: Some("text/csv".into()), ..Default::default() };
    repo.put(run, "orders/today.csv", Bytes::from("order,customer\n7,3\n"), &csv).await?;
    repo.commit(run, "nightly orders", BTreeMap::new(), Some("airflow@example.com".into())).await?;

    for change in repo.diff("main", run).await? {
        println!("{} {:?} -> {:?}", change.path, change.left.map(|e| e.size), change.right.map(|e| e.size));
    }
    let merged = repo.merge(run, "main", &MergeOptions::default(), None).await?;
    println!("main is now {merged}");
    repo.delete_branch(run).await
}
```

- Writes go to a branch and stay **uncommitted** until `commit`. `commit_changes` uploads and commits a whole batch in one step, without staging. `main` is protected by default, so it only changes through merges.
- `merge` fails with `Error::Conflict` when both sides changed the same paths. Set `MergeOptions::strategy` to resolve them, or fix the branch first.
- Large objects: `read_stream`, `read_range`, `put_stream` and `upload_stream` work in constant memory. `get_range` fetches a byte range.
- `log`, `history` (commits that changed a path), `list_dir` (one directory level, paginated), `copy`, `rename` and `delete_prefix` cover the rest of the git-style operations. `fsck` and `verify_signatures` check integrity.

## Several writers at once

Give each pipeline run its own branch and merge it: a merge detects when both sides changed the same path. On a shared branch, `commit_changes` takes the head its changes are based on, `ExpectedHead::Paths(repo.resolve(branch).await?)`, and fails with `Error::HeadMoved` if one of its paths changed since ([design 0017](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/design/0017-expected-head.md)). Retrying a write after a timeout can still apply it twice. [Consistency guarantees and limits](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/consistency.md) lists what holds and what doesn't yet.

## Errors

Every method returns `ledge_rs_core::Result`. The server answers with RFC 9457 problem documents, which the client maps back to the same `ledge_rs_core::Error` variants the embedded backend returns. For example, `NotFound`, `Conflict`, `BranchProtected`, `Unauthenticated`, `Forbidden` and `ConcurrentUpdate`. See [docs/errors.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/errors.md).

A server over its rate limit answers `429` without running the request ([design 0014](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/design/0014-request-limits.md)). The client waits for `Retry-After` (at most 30 s, with jitter) and sends it again, up to three times. A streamed upload (`put_stream`, `upload_stream`) can't be sent twice, so its `429` is returned. After the retries, the error is `Error::Remote { status: 429, kind: "rate-limited", .. }`.

A `503` with the problem type `concurrent-update` also means nothing changed: the branch kept moving, or the merge queue was full ([design 0019](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/design/0019-merge-queue.md)). The client retries it twice, after `Retry-After`, under the same rules. Any other `503` is returned at once.

## Admin

`Client` also manages repositories (`list_repos`, `create_repo`, `delete_repo`) and, for global admins, role bindings (`list_access`, `grant_access`, `revoke_access`); see [ADR 0008](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/adr/0008-rbac-roles-and-scopes.md).
