# 0002: The ledge service (HTTP API, auth, Kubernetes)

- **Status:** Draft. Needs review before the API is frozen.
- **Date:** 2026-12-17
- **Crates:** `ledge-rs-server` (new), `ledge-rs-client` (new), `ledge-rs-core`, `ledge-rs-py`, `ledge-rs-cli`
- **Decisions this builds on** (2026-12-17, Gian):
  - the API mimics **git** semantics and vocabulary;
  - the public APIs work both **embedded** and **through the service**, behind one interface;
  - **OIDC** authentication, no RBAC;
  - **GHCR** and the GitHub ecosystem;
  - stay **cost-free** (anything that costs money is raised first).

## Problem

ledge-rs ships as a service that teams deploy on Kubernetes, plus Rust and Python APIs. Orchestrator integrations (the Dagster and rivers IO managers) live in other repositories and use the public APIs. This note defines the HTTP API, authentication, the client story, and deployment.

## Shape of the service

```mermaid
flowchart LR
    subgraph k8s [Kubernetes]
        svc[Service / Ingress] --> p1[ledge-server pod]
        svc --> p2[ledge-server pod]
        cron[CronJob: ledge gc] -.-> s3
    end
    cli[ledge CLI] -->|HTTPS + OIDC token| svc
    py[ledgers.Repository.connect] -->|HTTPS + OIDC token| svc
    rs[ledge_rs_client::Client] -->|HTTPS + OIDC token| svc
    p1 --> s3[(S3 bucket)]
    p2 --> s3
    emb[embedded Repository.s3] -->|same protocol: CAS on refs| s3
    idp[OIDC provider] -. JWKS .-> p1
    idp -. JWKS .-> p2
```

- **Stateless.** All state is in the bucket (design 0001), so pods are interchangeable. Scaling means more replicas; there is no leader election, StatefulSet or database. The only in-memory state is caches of immutable objects.
- **Embedded and service clients can share a bucket.** Both use the same compare-and-swap protocol, so a batch job can write embedded while users go through the service. Auth applies only to the service path; embedded access is governed by bucket IAM.

## Repositories and the catalog

The server is configured with one **storage root**, for example `s3://bucket/ledge`. Repository `<name>` lives at `<root>/repos/<name>/` as a normal design-0001 repository. Listing repositories means listing that prefix: the catalog *is* the layout, and there is no separate index to keep consistent.

- Create: `Repository::create` (its settings object is written create-only, so two concurrent creates cannot both win).
- Delete: removes the repository's settings object first, so it disappears immediately. Its objects become garbage for a storage-level sweep (a later, separate `ledge gc --repository-deleted`).
- Names: `[a-z0-9][a-z0-9-]{2,62}` (DNS-label-like; safe in URLs and prefixes).

Per-repository storage locations (one bucket per repository) are a later extension.

## HTTP API: git vocabulary, REST shape

Base path `/api/v1`. The body is JSON unless it is object content. This is not git's wire protocol: that would force ledge's data into git's object format. Instead, **each endpoint is named after the git operation it performs and has the same semantics**. The resource layout follows common REST conventions, similar to GitHub's REST API.

| git | Method and path | Notes |
| --- | --- | --- |
| (create repo) | `POST /repos` `{name, default_branch}` | 201; 409 if it exists |
| | `GET /repos`, `GET /repos/{repo}`, `DELETE /repos/{repo}` | |
| `git branch` | `GET /repos/{repo}/branches` | |
| `git branch <name> <start>` | `POST /repos/{repo}/branches` `{name, start}` | `start` is any ref expression |
| `git branch -d` | `DELETE /repos/{repo}/branches/{branch}` | the default branch cannot be deleted |
| `git tag` | `GET/POST /repos/{repo}/tags`, `DELETE /repos/{repo}/tags/{tag}` | |
| `git rev-parse` | `GET /repos/{repo}/refs/{ref}` → `{commit}` | `ref` is a URL-encoded ref expression (`main~2`) |
| `git show <commit>` | `GET /repos/{repo}/commits/{id}` | |
| `git log` | `GET /repos/{repo}/refs/{ref}/log?limit=&after=` | cursor pagination |
| `git ls-tree` | `GET /repos/{repo}/refs/{ref}/tree?prefix=&after=&limit=` | branch refs include uncommitted changes |
| `git cat-file` / `show ref:path` | `GET /repos/{repo}/refs/{ref}/objects/{*path}` | streams bytes; `HEAD` returns stat headers |
| (stat) | `GET /repos/{repo}/refs/{ref}/stat/{*path}` | JSON entry |
| `git add` | `PUT /repos/{repo}/branches/{branch}/objects/{*path}` | body = bytes; `Content-Type`; metadata via `x-ledge-meta-*` headers |
| `git rm` | `DELETE /repos/{repo}/branches/{branch}/objects/{*path}` | |
| `git status` | `GET /repos/{repo}/branches/{branch}/status` | |
| `git restore` / `git reset` (soft) | `POST /repos/{repo}/branches/{branch}/reset` `{prefix?, path?}` | discards uncommitted changes |
| `git reset --hard` | `POST /repos/{repo}/branches/{branch}/reset` `{hard: "<ref>"}` | |
| `git commit` | `POST /repos/{repo}/branches/{branch}/commits` `{message, metadata}` | commits staged changes |
| (batch commit) | `POST /repos/{repo}/uploads` (bytes → `{entry}`), then `POST …/commits` `{message, metadata, changes: {path: entry\|null}}` | `commit_changes`: atomic, bypasses staging |
| `git diff a..b` | `GET /repos/{repo}/compare/{base}...{head}` | GitHub-style compare path |
| `git merge` | `POST /repos/{repo}/branches/{dest}/merge` `{source, strategy, message}` | 409 with paths on conflict; 409 dirty |
| `git revert` | `POST /repos/{repo}/branches/{branch}/revert` `{commit, parent?}` | |
| `git gc` | `POST /repos/{repo}/gc` `{grace_seconds, dry_run}` | normally run as a CronJob instead |

**Object paths** are the remainder of the URL (`{*path}`), percent-decoded, so `a/b/c.parquet` needs no escaping. **Ref expressions** in the path must be percent-encoded (`~` is safe; `^` becomes `%5E`). Branch writes use `/branches/`, reads use `/refs/`, so the URL shows whether an operation can change state.

**Errors** use [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) `application/problem+json`, with a stable `type` slug per core error:

| core error | HTTP | type |
| --- | --- | --- |
| `NotFound` | 404 | `not-found` |
| `AlreadyExists` | 409 | `already-exists` |
| `Conflict(paths)` | 409 | `merge-conflict` (+ `paths`) |
| `DestinationDirty` | 409 | `dirty-branch` |
| `NoChanges`, `NothingToMerge` | 409 | `no-changes`, `nothing-to-merge` |
| `ConcurrentUpdate` | 503 + `Retry-After` | `concurrent-update` |
| `Invalid` | 422 | `invalid-argument` |
| unauthenticated / bad token | 401 + `WWW-Authenticate: Bearer` | `unauthenticated` |
| store failure | 502 | `storage-error` |

**Contract.** The OpenAPI document is generated from the code (`utoipa`, MIT/Apache-2.0) and served at `/api/v1/openapi.json`. Clients are written by hand against it. (lakeFS's own spec is off-limits under the clean-room rules; ours is our own.)

**Not now:**
- presigned URLs for direct-to-S3 data transfer (the server streams bytes in v1);
- multipart uploads larger than one request;
- an async merge API.

## Authentication: OIDC bearer tokens, no RBAC

- Every `/api/v1` request needs `Authorization: Bearer <JWT>`.
- The server validates the token against configured **issuers**: discovery via `/.well-known/openid-configuration`, then JWKS. It checks signature, `iss`, `aud` (configured audience), `exp` and `nbf`. Keys are cached and refreshed on an unknown `kid`. Several issuers may be configured: for example, the cluster's issuer for workloads plus a company IdP for humans.
- **Identity → committer.** The committer is taken from a configurable claim (default `email`, falling back to `sub`) and recorded in commits. Clients cannot choose a committer when using the service.
- **No RBAC.** A valid token from a trusted issuer grants full access. A coarse gate is optional: `allowed_subjects` / `required_claims` (e.g. `groups` contains `data-eng`).
- **Who gets tokens, at no cost:**
  - *Workloads in Kubernetes:* projected service-account tokens, with the cluster as the OIDC issuer (standard, no extra infrastructure).
  - *CI:* GitHub Actions OIDC tokens (`token.actions.githubusercontent.com`).
  - *Humans:* any OIDC IdP the team already has (Google, Entra ID, Keycloak, Dex). The CLI takes a token from `LEDGE_TOKEN`; an OIDC device-flow login (`ledge login`) comes later.
- **Local development:** `auth.mode = "none"` must be set explicitly, and the server logs a warning on every start.
- Probes (`/healthz`, `/readyz`) and `/metrics` are unauthenticated, but can be served on a separate port so they stay inside the cluster.

Library: `jsonwebtoken` (MIT) for validation; discovery and JWKS fetched with the HTTP client already in the dependency tree.

## Public APIs: one interface, two backends

- **Rust:** a new `ledge-rs-client` crate provides `Client` (HTTP) and `RemoteRepository`, with the same method names and types as `ledge_rs_core::Repository`. A shared async trait `ledge_rs_core::api::Repo` is implemented by both, so integrations can be generic over it.
- **Python:** `ledgers.Repository.connect(url, repo, token=None)` returns the same `Repository` class as `.s3()`, `.local()` and `.in_memory()`, backed by the HTTP client. Same methods, same exceptions. The token defaults to `LEDGE_TOKEN`, or to a projected service-account token file when `LEDGE_TOKEN_FILE` is set.
- **CLI:** `--repo https://ledge.example.com/my-repo` (or `LEDGE_REPO`) selects the HTTP backend.

## Operations

- **Configuration:** a TOML file plus `LEDGE_*` environment overrides, covering storage root, listen addresses, auth issuers, audience and log format. S3 credentials come from the standard AWS chain: IRSA/Pod Identity on EKS, Workload Identity on GKE, or env/secret elsewhere.
- **Observability:**
  - structured logs (`tracing`, JSON in production) with a request id;
  - Prometheus `/metrics` with request rate, latency and errors per route, plus core counters (requests to object storage, CAS conflicts);
  - OpenTelemetry tracing later.
- **Probes:** `/healthz` reports the process as alive. `/readyz` reports that the storage root is reachable (a cheap LIST) and that issuer metadata has been fetched.
- **Graceful shutdown:** on SIGTERM, stop accepting connections and drain in-flight requests (Kubernetes termination grace period).

## Packaging and deployment (GitHub ecosystem, cost-free)

- **Image:** `ghcr.io/gfvioli/ledge-rs`, multi-arch (amd64, arm64), built in GitHub Actions with Docker Buildx. The base is `gcr.io/distroless/cc-debian12:nonroot`, holding both `ledge-server` and `ledge` (so the GC CronJob uses the same image). Tags are `sha-<short>` on `main` and `vX.Y.Z` on release, with SBOM and provenance attestations (free on GitHub).
- **Helm chart:** `deploy/helm/ledge`, published as an OCI artifact to `ghcr.io/gfvioli/charts/ledge`. It contains:
  - Deployment (2 replicas, non-root, read-only rootfs, probes);
  - Service, optional Ingress, PodDisruptionBudget, optional HPA;
  - ServiceAccount (annotations for cloud IAM);
  - ConfigMap;
  - optional GC CronJob (`ledge gc --delete --grace 24h`).
- **End-to-end test in CI:** a `kind` cluster runs RustFS as a pod (its official container image) and the chart installs the freshly built image. Then `ledge` and `ledgers` run the milestone workflow through the Service, with OIDC tokens from the cluster's own service-account issuer. Everything is free on GitHub-hosted runners.
- **Releases:** release-please or a tag workflow later, publishing crates.io, PyPI (trusted publishing via OIDC, no stored secrets) and GHCR.
- **Cost watch:** Actions minutes and GHCR storage are free for public repositories, and limited (2,000 min/month, 500 MB) for private ones. Image builds and the kind job will consume most of that. If the limit becomes a problem, the free options are making the repository public or running heavy jobs only on PRs and `main`.

## Alternatives considered

- **git smart-HTTP protocol** (so `git clone` works): it would force git's object model (blobs, trees, packfiles) onto data-lake objects of many GBs. Rejected; we keep git's *semantics*.
- **gRPC:** an efficient, typed contract, but less accessible from curl, browsers and the generic HTTP tooling data teams use. It could be added later next to REST.
- **API keys instead of OIDC:** simpler, but secrets to rotate and no identity. OIDC reuses identities the organization already has.
- **Server-side catalog in a database:** unnecessary, because the storage layout is the catalog.

## Open questions

1. A **`main` protection** option: refuse direct commits to the default branch so only merges land? It is cheap to add and is a common git-hosting feature (the lakeFS docs list a "protect branches" guide; we have not read it). Proposed as an opt-in repository setting.
2. **Commit signing and author vs committer:** git separates them. We could record the token identity as committer and accept an optional `author` from trusted service accounts.
3. **Server-side streaming of very large objects:** v1 streams through memory chunks. Multi-GB objects need multipart upload to S3; planned with presigned URLs.

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| git command semantics (git-scm.com documentation) | general knowledge | branch/tag/log/diff/merge/reset/revert/rev-parse semantics and naming |
| GitHub REST API conventions (docs.github.com) | general knowledge | resource layout, compare path `base...head` |
| RFC 9457 (Problem Details for HTTP APIs) | general knowledge | error format |
| OpenID Connect Core / Discovery, RFC 7519 (JWT) | general knowledge | token validation |
| Kubernetes service-account token projection, GitHub Actions OIDC | general knowledge | cost-free token sources |
| <https://docs.lakefs.io/concepts/internals/> | 2026-12-17 | (only via design 0001; nothing new from lakeFS here) |

- [x] I did not consult lakeFS source code (any version) for this design.
