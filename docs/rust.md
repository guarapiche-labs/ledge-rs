# Rust crates

ledge-rs is a Cargo workspace. The library crates are published on [crates.io](https://crates.io/search?q=ledge-rs), and their API reference is on [docs.rs](https://docs.rs), built with all features. The `ledge` CLI and `ledge-server` are binaries; install them with `cargo install` or use the container image.

| Crate | What it is | Features | API reference |
| --- | --- | --- | --- |
| `ledge-rs-core` | The versioning engine: repositories, branches, commits, merges, diffs, the `Repo` trait, the `Catalog` of repositories, `fsck` and `gc`. Embedded straight on a bucket. | `s3` (AWS S3 and S3-compatible), `azure` (Azure Blob / ADLS Gen2); local disk and memory always | [docs.rs/ledge-rs-core](https://docs.rs/ledge-rs-core) |
| `ledge-rs-client` | HTTP client for `ledge-server`. `RemoteRepository` implements the same `Repo` trait. | — | [docs.rs/ledge-rs-client](https://docs.rs/ledge-rs-client) |
| `ledge-rs-tables` | Tabular files (CSV, TSV, Parquet, JSON lines) as Arrow, and multiset row-level diffs. | — | [docs.rs/ledge-rs-tables](https://docs.rs/ledge-rs-tables) |
| `ledge-rs-ui` | The server-rendered web UI, as an `axum` router to mount. | `sql` (default; read-only SQL with Apache DataFusion) | [docs.rs/ledge-rs-ui](https://docs.rs/ledge-rs-ui) |
| `ledge-rs-server` | `ledge-server`: the REST API, authentication, roles, audit log and request limits, also usable as a library. | — | [docs.rs/ledge-rs-server](https://docs.rs/ledge-rs-server) |
| `ledge-rs-cli` | The `ledge` binary. | `ui`, `sql`, `tables` (all default); `--no-default-features` builds a lean CLI without DataFusion, Arrow or axum | — |

The HTTP API is described by an OpenAPI 3.1 document, served at `/api/v1/openapi.json` and kept in the repository as [`docs/api/openapi.json`](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/api/openapi.json). Its error responses are listed on [Errors](errors.md).

## Embedded or remote: the `Repo` trait

Code written against `Arc<dyn Repo>` runs unchanged in-process (straight on the bucket, with `ledge_rs_core::Repository`) or through a server (with `ledge_rs_client::RemoteRepository`, its authentication, roles and audit log):

```rust
use std::sync::Arc;
use ledge_rs_core::Repo;

async fn publish(repo: Arc<dyn Repo>) -> ledge_rs_core::Result<()> {
    repo.create_branch("run-42", "main").await?;
    // … write, commit, then merge into main
    Ok(())
}
```

The client's own guide follows.

---

--8<-- "crates/ledge-rs-client/README.md"
