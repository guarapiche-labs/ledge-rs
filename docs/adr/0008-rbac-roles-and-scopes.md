# 0008: Authorization: four fixed roles, bound at global or repository scope

- **Status:** Accepted (2026-12-18, Gian; #78). Implemented in #28.
- **Date:** 2026-12-18
- **Issue:** [#27](https://github.com/guarapiche-labs/ledge-rs/issues/27) (epic [#72](https://github.com/guarapiche-labs/ledge-rs/issues/72)); plan: [design 0005](../design/0005-rbac.md)

## Context

Every authenticated principal can do everything except a few admin-only operations. Design 0004 makes ledge the only identity that object storage sees, so ledge's authorization *is* the access control for the data. v0.1 must ship with it.

Gian's answers to the open questions in design 0005 (2026-12-18):

1. **Fixed roles** first; custom roles later if needed.
2. **No path-level read restrictions** in v0.1: separate sensitive data into its own repository. Branch and path scopes are [#32](https://github.com/guarapiche-labs/ledge-rs/issues/32) (v0.4+).
3. **No anonymous access:** every request is authenticated (the existing `--auth none` development mode is unchanged).
4. **Pull requests come after RBAC:** approving will require `maintainer` on the destination.

## Decision

### Roles

Ordered: each role includes everything the previous one can do.

| Role | Can |
| --- | --- |
| `reader` | see the repository; list, read, stat, log, diff, compare; the web UI (including SQL) |
| `writer` | change **unprotected** branches: put/delete objects, upload, commit, reset, revert, merge into them; create branches and tags; delete unprotected branches |
| `maintainer` | the same on **protected** branches: merge into them, reset --hard, revert, delete them; delete tags |
| `admin` | repository settings (protection patterns), GC, delete the repository. **Global** admins also manage principals and role bindings, and create repositories. |

Branch protection stays a repository rule enforced by the core (protected branches accept only merges). RBAC decides **who** may perform an operation on a protected branch.

### Bindings and scopes

A binding grants a role to a **subject** at a **scope**:

- **Subjects:** a user (OIDC principal name), a group (OIDC groups claim; step [#29](https://github.com/guarapiche-labs/ledge-rs/issues/29)), or a service principal.
- **Scopes:** `*` (global) or a repository name pattern with `*` and `?` globs (`sales`, `bronze-*`).
- **Effective role** for a repository: the highest role among the bindings whose subject matches the caller and whose scope matches the repository. **No deny rules.**
- **Creating a repository** requires `admin` at a scope that matches the new name, so `admin` on `team-a-*` lets a team create its own repositories.
- **Listing repositories** returns only those where the caller has at least `reader`.
- A missing repository and a repository the caller can't read both return **404**, so names don't leak.

### Existing admin flags

- Service principals created with `admin: true`, the bootstrap admin, and the names in `LEDGE_ADMINS` are **global admins**, as today. They are implicit bindings that can't be revoked through the bindings API, only through their source.
- `--auth none` stays "everyone is an admin" (local development only).

### Defaults

- An authenticated principal with **no binding has no access** to any repository (it can still call `whoami`).
- `LEDGE_DEFAULT_ROLE` (unset by default) optionally grants a role to every authenticated principal at global scope, e.g. `reader` for organisation-wide read access.

### Storage and enforcement

- Bindings are a JSON document under `_ledge-server/` (next to the principals), updated with compare-and-swap. Each pod caches it for about 10 s. The pod that serves a change applies it immediately; other pods follow within the cache period.
- Integrity against direct bucket writes (a MAC keyed outside the bucket) comes with [#31](https://github.com/guarapiche-labs/ledge-rs/issues/31). Until then, design 0004 layer 1 (only ledge's identity can write the bucket) is the protection.
- One check, `authorize(principal, repository, action)`. Every route declares its action, and a test fails if a route has none, so a new route can't ship unprotected.
- **Denials** return 403 (`forbidden`) for repositories the caller can read, and 404 otherwise.
- **Audit:** every grant and revoke is logged (who, subject, role, scope), and denials are counted in a metric.

### Management

- **API:** `GET/POST /api/v1/access` (list, grant) and `DELETE /api/v1/access/{id}` (revoke), global admins only.
- **CLI:** `ledge access list | grant <role> <subject> [--scope <pattern>] | revoke <id>` (subjects: `user:<name>`, `group:<name>`, `service:<name>`).
- `whoami` returns the caller's effective roles.

## Alternatives considered

- **Custom roles / permission lists:** more flexible, harder to reason about and to test. Fixed roles cover the known use cases (pipelines write, reviewers merge, everyone reads) and can be extended later without breaking bindings.
- **Deny rules:** needed only for exceptions to broad grants. With least-privilege grants and repository-per-sensitivity, they add complexity without a use case.
- **Bindings in an external policy engine (OPA, Cedar):** powerful, but a new dependency and a second system to operate. The single `authorize()` function keeps that option open.
- **Default `reader` for everyone authenticated:** convenient, but wrong for sensitive repositories. It is available as an explicit opt-in (`LEDGE_DEFAULT_ROLE`).

## Consequences

- **Breaking change** for deployments with auth on: principals without a binding lose access to repositories. Nothing is released yet (pre-0.1); the change is documented in `deploying.md`.
- The UI and all clients see filtered repository lists and 404s for repositories they can't read.
- Pull requests (#43), UI writes (#30) and the audit log (#31) build on these roles.
