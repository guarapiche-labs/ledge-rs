# 0002: The ledge service (HTTP API, auth, Kubernetes)

- **Status:** Accepted (PR #6). Implemented: HTTP API (PR #9), identity and authentication (PR #10), the `Repo` interface with embedded and HTTP backends (Rust `ledge-rs-client`, Python `Repository.connect`, CLI `LEDGE_REPO=https://…`; step 4). Packaging (step 5): Dockerfile, Helm chart, kind end-to-end test, GHCR publishing. OpenAPI document (#19): `GET /api/v1/openapi.json`, snapshot `docs/api/openapi.json`.
- **Date:** 2026-12-17
- **Crates:** `ledge-rs-server` (new), `ledge-rs-client` (new), `ledge-rs-core`, `ledge-rs-py`, `ledge-rs-cli`
- **Decisions this builds on** (2026-12-17, Gian):
  - the API mimics **git** semantics and vocabulary;
  - the public APIs work both **embedded** and **through the service**, behind one interface;
  - **OIDC** authentication, plus ledge-managed **service principals** with access keys;
  - **no general RBAC for now**; it is planned for later. The one exception, decided up front, is an **admin** role: only admins create identities and change repository settings;
  - **branch protection** as a ledge feature: on by default for the default branch, configurable;
  - commits record **author and committer** separately, as git does;
  - **GHCR** and the GitHub ecosystem;
  - choices stay **cost-free where possible**. The one paid option under consideration is a GitHub Team organization (see "Cost"). Anything else that costs money is raised first.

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

- **Stateless.** All state is in the bucket (design 0001), so pods are interchangeable. Scaling means more replicas; there is no leader election, StatefulSet or database. The only in-memory state is caches of immutable objects. Tree nodes and commits of **all** repositories share one byte budget (`LEDGE_CACHE_MIB`, default 128 MiB; #148). Entries are weighed by their decoded size in memory and evicted incrementally (`moka`, TinyLFU admission). Each repository handle reads through its own namespace, so a node cached for one repository never stands in for a node missing from another repository's storage. Hit and size metrics are `ledge_cache_*`.
- **Embedded and service clients can share a bucket.** Both use the same compare-and-swap protocol, so a batch job can write embedded while users go through the service. Auth applies only to the service path; embedded access is governed by bucket IAM.

## Repositories and the catalog

The server is configured with one **storage root**, for example `s3://bucket/ledge`. Repository `<name>` lives at `<root>/repos/<name>/` as a normal design-0001 repository. Listing repositories means listing that prefix: the catalog *is* the layout, and there is no separate index to keep consistent.

- Create: `Repository::create` (its settings object is written create-only, so two concurrent creates cannot both win).
- Delete: removes the repository's settings object first, so it disappears immediately. Its objects become garbage for a storage-level sweep (a later, separate `ledge gc --repository-deleted`).
- Names: `[a-z0-9][a-z0-9-]{2,62}` (DNS-label-like; safe in URLs and prefixes).
- Other replicas: each replica caches one handle per repository. When the handle's settings cache expires (10 s), it re-reads `repo.json`. If the repository is gone, or was deleted and **recreated** (a different creation time, default branch or tree parameters), the handle is dropped and the repository reopened with a fresh cache namespace (#187). Within those 10 s, a replica may still serve the old handle. Reusing a stale handle beyond that would report old settings, and could skip writing tree nodes that only exist in its cache.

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
| `git cat-file` / `show ref:path` | `GET /repos/{repo}/refs/{ref}/objects/{*path}` | streams bytes; `HEAD` returns stat headers; one `Range: bytes=…` per request (206 / 416, `If-Range` on the `ETag`; #118) |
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
| (settings) | `GET/PUT /repos/{repo}/settings` | e.g. `protected_branches`; PUT is admin-only |
| `git commit --author` | `author` field on the commit endpoints | committer is always the authenticated principal |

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
| `BranchProtected` | 403 | `branch-protected` |
| not an admin (principals, settings) | 403 | `forbidden` |
| unauthenticated / bad token | 401 + `WWW-Authenticate: Bearer` | `unauthenticated` |
| store failure | 502 | `storage-error` |

**Contract.** The OpenAPI document is generated from the code (`utoipa`, MIT/Apache-2.0) and served at `/api/v1/openapi.json`. Clients are written by hand against it. (lakeFS's own spec is off-limits under the clean-room rules; ours is our own.)

**Not now:** an async merge API. Large-object transfer is discussed below.

## Large objects: how bytes travel

Three ways a file's bytes can reach the bucket. They differ in who carries the data.

| | A. Stream through the server | B. Presigned URLs | C. Embedded client |
| --- | --- | --- | --- |
| Data path | client → ledge pod → S3 | client → S3 directly; ledge only signs URLs and commits metadata | client → S3 directly, with no server |
| Client needs | the ledge URL and a token | the ledge URL, a token, **and network access to the S3 endpoint** | **bucket credentials** |
| Server load | carries every byte; throughput scales with replicas | metadata only | none |
| Auth and audit | ledge sees and authorizes every byte | ledge authorizes each URL (short-lived, e.g. 15 min); S3 sees the transfer | bucket IAM only |
| Very large files | streamed with S3 multipart (parts of 5 MiB–5 GiB, up to 10,000 parts ≈ 5 TiB), constant memory | the client uploads presigned parts, then ledge completes the upload | `object_store` multipart |
| Complexity | lowest | medium: part signing, completion, checksum verification | already exists |
| Works from a laptop without S3 access | yes | no | no |

**Notes:**
- S3 accepts at most 5 GiB per single PUT; anything larger needs multipart in every option.
- `object_store` can sign URLs for S3, GCS and Azure, so B stays portable.
- Option B is how lakeFS describes its native clients working (they get locations, then talk to the object store directly), per its [architecture page](https://docs.lakefs.io/concepts/architecture/).
- Inside one cloud region, A and B transfer the same bytes. A uses more pod CPU and network but needs no extra network paths.

**Recommendation:**
- **v1: A**, with streaming multipart, so there is no size limit and memory stays constant.
- **Presigned downloads (B for reads)** soon after. They are cheap and safe, and offload the most common heavy path.
- **Presigned uploads (B for writes)** when a workload needs more throughput than a few pods can carry.
- **C** remains available to trusted batch jobs inside the cloud.

**Decided 2026-12-17 (Gian):** follow the recommendation: A in v1, B for reads and then for writes, C available. **When B is built is not decided yet.**

## Identity and authentication

No RBAC for now; it is planned for later. Every authenticated principal can do everything, with two exceptions reserved for admins: managing principals, and changing repository settings (below). Two kinds of principals exist.

### OIDC identities (humans and platform workloads)

- Requests carry `Authorization: Bearer <JWT>`.
- The server validates the token against configured **issuers**: discovery via `/.well-known/openid-configuration`, then JWKS. It checks signature, `iss`, `aud` (configured audience), `exp` and `nbf`. Keys are cached and refreshed on an unknown `kid`. Several issuers may be configured: for example, the cluster's issuer for workloads plus a company IdP for humans.
- The principal name comes from a configurable claim: default `email`, falling back to `sub`.
- An optional coarse gate (`allowed_subjects` / `required_claims`, e.g. `groups` contains `data-eng`) limits who gets in at all. This is not RBAC: it is an entry check.
- **Cost-free token sources:**
  - *Kubernetes workloads:* projected service-account tokens, with the cluster as the OIDC issuer.
  - *CI:* GitHub Actions OIDC tokens.
  - *Humans:* any IdP the team already has (Google, Entra ID, Keycloak, Dex). The CLI takes a token from `LEDGE_TOKEN`; `ledge login` (OIDC device flow) comes later.

### Service principals with access keys (ledge-managed identities)

The equivalent of a cloud "service principal" or "managed identity": an identity that ledge itself creates, for pipelines and CI/CD, and for early testing before an IdP is wired up.

- A service principal has a **name** and one or more **access keys**. A key is an `access_key_id` (public, like a username) plus a `secret` (like a password). The secret is shown **once** at creation and stored only as an Argon2id hash.
- **Use:** `Authorization: Basic base64(access_key_id:secret)` on any request. Verification results are cached in memory for a short time, so Argon2 does not run on every request.
- **Storage:** in the bucket, under `<root>/_ledge-server/principals/<name>.json`, written with the same create-only and compare-and-swap rules as refs. No database is needed. Keys can be created, listed (id, creation time, last four characters) and revoked. A revoked key stops working within the cache lifetime (default 60 s).
- **Admin flag.** Some principals are **admins**: they may create and delete principals and keys, and change repository settings such as branch protection. Everything else is open to every authenticated principal. This is the minimum needed to stop any user from minting identities; it is the hook where RBAC will attach later.
- **Bootstrap:** the first admin service principal comes from configuration, for example a Kubernetes Secret holding `LEDGE_BOOTSTRAP_ADMIN_KEY_ID` / `LEDGE_BOOTSTRAP_ADMIN_SECRET`. It is created on first start if missing and acts as the CI/CD identity. OIDC identities become admins through a configured list (`admins = ["alice@example.com"]`).
- **Endpoints:** `GET/POST /api/v1/principals`, `DELETE /api/v1/principals/{name}`, `POST/GET /api/v1/principals/{name}/keys`, `DELETE /api/v1/principals/{name}/keys/{id}`, and `GET /api/v1/whoami`.

### Author and committer

Commits record both, as git does:
- **committer**: always the authenticated principal (OIDC identity or service principal). It cannot be chosen by the client.
- **author**: optional, set by the client; defaults to the committer.

Typical use: a CI/CD service principal commits a pipeline run's outputs (committer `ci-pipeline`) with the run's triggering user as author. Like git, the author is a claim rather than a verified identity, and the committer is what auditing relies on. This adds an `author` field to the core `Commit`; that is a format change, and the format is not yet stable.

### Local development

`auth.mode = "none"` must be set explicitly. The server then logs a warning on every start and records the committer as `anonymous`.

Probes (`/healthz`, `/readyz`) and `/metrics` are unauthenticated, but can be served on a separate port so they stay inside the cluster.

**Libraries:**
- `jsonwebtoken` (MIT) for JWT validation;
- `argon2` (MIT/Apache-2.0) for secrets;
- discovery and JWKS fetched with the HTTP client already in the dependency tree.

## Branch protection

A ledge feature, separate from GitHub's own branch protection on this repository.

- **Repository setting** `protected_branches`: a list of glob patterns. The default is the default branch (`["main"]`). Admins change it with `PUT /api/v1/repos/{repo}/settings`. It is stored in the repository's settings object and updated by compare-and-swap.
- **A protected branch accepts only merges.** It refuses direct writes (`put`, `delete`), `commit`, `commit_changes`, `reset`, `reset --hard` and `revert`. To revert on `main`, revert on a branch and merge it. A protected branch also cannot be deleted.
- **Enforced in the core,** so embedded clients honor it too. Embedded clients have bucket credentials and could bypass it by writing raw objects, so for them it is a guardrail, not a security boundary. Through the service it is enforced.
- **Error:** `BranchProtected` → HTTP 403, `type: branch-protected`.
- **This matches the run-branch pattern exactly:** runs write to their own branch and land on `main` only by merge.

## Public APIs: one interface, two backends

- **Rust:** a new `ledge-rs-client` crate provides `Client` (HTTP) and `RemoteRepository`, with the same method names and types as `ledge_rs_core::Repository`. A shared async trait `ledge_rs_core::api::Repo` is implemented by both, so integrations can be generic over it. Object bytes can be read and written whole (`get`, `get_range`, `put`, `upload`) or **streamed** in constant memory (`read_stream`, `read_range`, `put_stream`, `upload_stream`; #146). The HTTP backend's streaming reads take the entry from `stat`, then check the `GET` response's `ETag` against it (and send `If-Range` for ranges), retrying if the object changed in between, so the entry always describes the bytes streamed. Large or unknown-size objects (the UI's download, `ledge put`/`cat`) always use the streaming methods.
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

- **Image:** `ghcr.io/guarapiche-labs/ledge-rs`, multi-arch (amd64, arm64), built in GitHub Actions with Docker Buildx. The base is `gcr.io/distroless/cc-debian12:nonroot`, holding both `ledge-server` and `ledge` (so the GC CronJob uses the same image). Tags are `sha-<short>` on `main` and `vX.Y.Z` on release, with SBOM and provenance attestations (free on GitHub).
- **Helm chart:** `deploy/helm/ledge`, published as an OCI artifact to `ghcr.io/guarapiche-labs/charts/ledge`. It contains:
  - Deployment (2 replicas, non-root, read-only rootfs, probes);
  - Service, optional Ingress, PodDisruptionBudget, optional HPA;
  - ServiceAccount (annotations for cloud IAM);
  - ConfigMap;
  - optional GC CronJob (`ledge gc --delete --grace 24h`).
- **End-to-end test in CI:** a `kind` cluster runs RustFS as a pod (its official container image) and the chart installs the freshly built image. Then `ledge` and `ledgers` run the milestone workflow through the Service, with OIDC tokens from the cluster's own service-account issuer. Everything is free on GitHub-hosted runners.
- **Releases:** release-please or a tag workflow later, publishing crates.io, PyPI (trusted publishing via OIDC, no stored secrets) and GHCR.
- **Cost** (checked against GitHub's docs on 2026-12-17):

  | Item | Private repo (current) | Public repo |
  | --- | --- | --- |
  | Actions, standard runners | included compute of **$12/month** on Free ($18 on Pro/Team), i.e. about **2,000 Linux minutes** at $0.006/min; usage is **blocked** (not billed) at the quota when no payment method is on file | **free** |
  | GHCR container images | storage and bandwidth **currently free** (GitHub promises at least one month's notice before changing this) | free |
  | Other GitHub Packages (e.g. npm, Maven) | 500 MB on Free, 2 GB on Pro/Team | free |
  | Branch protection / rulesets on this repo | needs **Pro** (personal) or **Team** (organization, **$4 per user/month**) | free on every plan |

  Today a push costs about 6–8 job-minutes. Image builds and the kind job will add more, so a busy month on a private repository can reach the quota. **The paid option under consideration is a GitHub Team organization**, discussed on PR #6. Everything else in this design is free.

## Alternatives considered

- **git smart-HTTP protocol** (so `git clone` works): it would force git's object model (blobs, trees, packfiles) onto data-lake objects of many GBs. Rejected; we keep git's *semantics*.
- **gRPC:** an efficient, typed contract, but less accessible from curl, browsers and the generic HTTP tooling data teams use. It could be added later next to REST.
- **Only API keys, or only OIDC:** keys alone mean secrets to rotate and no link to the organization's identities; OIDC alone makes early testing and CI/CD service identities depend on an IdP. We do both: OIDC for people and platform workloads, access keys for ledge-managed service principals.
- **Server-side catalog in a database:** unnecessary, because the storage layout is the catalog.

## Resolved and open questions

Resolved 2026-12-17 (Gian):
1. **Branch protection** in ledge: yes, on by default for the default branch, configurable (see "Branch protection").
2. **Author vs committer:** yes, including service principals as CI/CD identities (see "Identity and authentication").
3. **RBAC:** not for now; planned later.
4. **Access keys** (username/password-like) next to OIDC: yes.

5. **Admin role:** only admins create identities (principals and keys), and admins change repository settings. This is the first, deliberately minimal piece of RBAC.
6. **Large objects:** stream through the server in v1; presigned URLs for reads, then writes; embedded clients as they are now.

Open:
1. **When to build presigned URLs** (option B in "Large objects"): not decided yet.

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| git command semantics (git-scm.com documentation) | general knowledge | branch/tag/log/diff/merge/reset/revert/rev-parse semantics and naming |
| GitHub REST API conventions (docs.github.com) | general knowledge | resource layout, compare path `base...head` |
| RFC 9457 (Problem Details for HTTP APIs) | general knowledge | error format |
| OpenID Connect Core / Discovery, RFC 7519 (JWT) | general knowledge | token validation |
| <https://docs.github.com/en/get-started/learning-about-github/githubs-plans>, <https://docs.github.com/en/billing/concepts/product-billing/github-actions>, <https://docs.github.com/en/billing/concepts/product-billing/github-packages>, <https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches>, <https://github.com/pricing> | 2026-12-17 | cost table |
| <https://docs.lakefs.io/concepts/architecture/> | 2026-10-17 | presigned-URL data path of lakeFS's native clients |
| Kubernetes service-account token projection, GitHub Actions OIDC | general knowledge | cost-free token sources |
| <https://docs.lakefs.io/concepts/internals/> | 2026-12-17 | (only via design 0001; nothing new from lakeFS here) |

- [x] I did not consult lakeFS source code (any version) for this design.
