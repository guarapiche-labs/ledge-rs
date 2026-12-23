//! HTTP routes: git operations as REST resources (design note 0002).
//!
//! Handler convention: `s` = state, `p` = principal, `b` = request body.

#![allow(clippy::many_single_char_names)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Extension, Json, Router};
use futures::TryStreamExt;
use ledge_rs_core::{
    ByteRange, Change, CommitId, CopyOptions, DataCheck, Entry, Error, FsckOptions, FsckReport,
    GcOptions, MergeOptions, MergeStrategy, ObjectOptions, Repository, ResetScope,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;
use utoipa::{IntoParams, ToSchema};

use crate::access::{Binding, Role, Subject};
use crate::error::{ApiError, ApiResult};
use crate::identity::{AuthMode, Principal, authenticate};
use crate::limits::{BodyLimits, too_large};
use ledge_rs_core::Catalog;

/// Shared state of all handlers.
#[derive(Debug)]
pub struct AppState {
    /// Repositories.
    pub catalog: Catalog,
    /// Authentication mode.
    pub auth: AuthMode,
}

const META_PREFIX: &str = "x-ledge-meta-";

/// The full application router (API + probes). Metrics are served separately.
pub fn router(state: Arc<AppState>) -> Router {
    router_with_audit(state, Arc::new(crate::audit::Audit::default()))
}

/// Like [`router`], configured with an explicit [`crate::audit::Audit`] sink.
pub fn router_with_audit(state: Arc<AppState>, audit: Arc<crate::audit::Audit>) -> Router {
    router_with_limits(state, audit, BodyLimits::default())
}

/// Like [`router_with_audit`], with explicit body sizes (design 0014).
pub fn router_with_limits(
    state: Arc<AppState>,
    audit: Arc<crate::audit::Audit>,
    body: BodyLimits,
) -> Router {
    let api = Router::new()
        .route("/whoami", get(whoami))
        .route("/signing-keys", get(signing_keys))
        .route("/audit", get(get_audit))
        .route("/principals", get(list_principals).post(create_principal))
        .route(
            "/principals/{name}",
            get(get_principal).delete(delete_principal),
        )
        .route("/principals/{name}/keys", post(create_key))
        .route("/principals/{name}/keys/{id}", delete(delete_key))
        .route("/access", get(list_access).post(grant_access))
        .route("/access/{id}", delete(revoke_access))
        .route("/repos", get(list_repos).post(create_repo))
        .route("/repos/{repo}", get(get_repo).delete(delete_repo))
        .route(
            "/repos/{repo}/settings",
            get(get_settings).put(put_settings),
        )
        .route(
            "/repos/{repo}/branches",
            get(list_branches).post(create_branch),
        )
        .route(
            "/repos/{repo}/branches/{branch}",
            get(get_branch).delete(delete_branch),
        )
        .route(
            "/repos/{repo}/branches/{branch}/objects/{*path}",
            put(put_object).delete(delete_object),
        )
        .route(
            "/repos/{repo}/branches/{branch}/objects",
            delete(delete_prefix),
        )
        .route("/repos/{repo}/branches/{branch}/copy", post(copy))
        .route("/repos/{repo}/branches/{branch}/move", post(move_paths))
        .route("/repos/{repo}/branches/{branch}/status", get(status))
        .route("/repos/{repo}/branches/{branch}/commits", post(commit))
        .route("/repos/{repo}/branches/{branch}/merge", post(merge))
        .route("/repos/{repo}/branches/{branch}/reset", post(reset))
        .route("/repos/{repo}/branches/{branch}/revert", post(revert))
        .route("/repos/{repo}/tags", get(list_tags).post(create_tag))
        .route("/repos/{repo}/tags/{tag}", delete(delete_tag))
        .route("/repos/{repo}/refs/{reference}", get(rev_parse))
        .route("/repos/{repo}/refs/{reference}/log", get(log))
        .route("/repos/{repo}/refs/{reference}/tree", get(tree))
        .route("/repos/{repo}/refs/{reference}/verify", get(verify))
        .route(
            "/repos/{repo}/refs/{reference}/objects/{*path}",
            get(get_object),
        )
        .route("/repos/{repo}/refs/{reference}/stat/{*path}", get(stat))
        .route("/repos/{repo}/commits/{id}", get(show_commit))
        .route("/repos/{repo}/compare/{spec}", get(compare))
        .route("/repos/{repo}/uploads", post(upload))
        .route("/repos/{repo}/gc", post(gc))
        .route("/repos/{repo}/fsck", post(fsck))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate))
        // Public, like the probes: the API description (#19).
        .route("/openapi.json", get(openapi_json))
        .layer(DefaultBodyLimit::max(body.json))
        .layer(Extension(body))
        .layer(middleware::from_fn_with_state(body, problem_for_too_large));

    Router::new()
        .nest("/api/v1", api)
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .fallback(not_found)
        .route_layer(middleware::from_fn(crate::observability::track))
        .route_layer(middleware::from_fn(crate::audit::requests))
        .layer(crate::audit::layer(audit))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .with_state(state)
}

// ---- helpers -----------------------------------------------------------------

/// The repository, acting as the caller (committer) with an optional author.
async fn repo_as(
    s: &AppState,
    name: &str,
    p: &Principal,
    author: Option<String>,
) -> ApiResult<Repository> {
    Ok(s.catalog
        .get(name)
        .await?
        .with_identity(p.name.clone(), author)
        .with_context(ledge_rs_core::AuditContext {
            request_id: p.request_id.clone(),
            principal_kind: Some(p.kind.to_owned()),
            admin: p.admin,
        }))
}

// ---- authorization (ADR 0008) ---------------------------------------------------

/// The caller's role in `repo` (everything when authentication is off).
async fn role_in(s: &AppState, p: &Principal, repo: &str) -> ApiResult<Option<Role>> {
    match &s.auth {
        AuthMode::None => Ok(Some(Role::Admin)),
        AuthMode::Enforced(a) => Ok(a.access.role(p, repo).await?),
    }
}

/// Require `role` in `repo`. Callers who can't read the repository get the
/// same 404 as for a missing one, so names don't leak.
async fn need(s: &AppState, p: &Principal, repo: &str, role: Role) -> ApiResult<()> {
    match role_in(s, p, repo).await? {
        Some(r) if r >= role => Ok(()),
        has => {
            metrics::counter!("ledge_authz_denied_total", "needed" => role.as_str()).increment(1);
            tracing::info!(principal = %p.name, repo, needed = role.as_str(), has = has.map(Role::as_str), "access denied");
            match has {
                Some(r) => Err(ApiError::forbidden(format!(
                    "{} is {} in repository {repo}; this needs {}",
                    p.name,
                    r.as_str(),
                    role.as_str()
                ))),
                None => Err(Error::NotFound(format!("repository {repo}")).into()),
            }
        }
    }
}

/// Require the role for changing `branch`: `writer`, or `maintainer` if it is protected.
async fn need_on_branch(s: &AppState, p: &Principal, repo: &str, branch: &str) -> ApiResult<()> {
    need(s, p, repo, Role::Reader).await?;
    let protected = s.catalog.get(repo).await?.is_protected(branch).await?;
    let role = if protected {
        Role::Maintainer
    } else {
        Role::Writer
    };
    need(s, p, repo, role).await
}

/// Require a global admin (admin flag, `LEDGE_ADMINS`, or `admin` at scope `*`).
async fn require_global_admin(s: &AppState, p: &Principal) -> ApiResult<()> {
    let ok = match &s.auth {
        AuthMode::None => true,
        AuthMode::Enforced(a) => a.access.is_global_admin(p).await?,
    };
    if ok {
        Ok(())
    } else {
        Err(ApiError::forbidden(format!(
            "{} is not a global admin",
            p.name
        )))
    }
}

fn commit_json(id: CommitId, c: &ledge_rs_core::Commit) -> Value {
    json!({
        "id": id.to_string(),
        "parents": c.parents.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "tree": c.tree.to_string(),
        "generation": c.generation,
        "message": c.message,
        "committer": c.committer,
        "author": c.author.as_deref().unwrap_or(&c.committer),
        "time_ms": c.time_ms,
        "metadata": c.metadata,
        "signature": c.signature,
    })
}

fn change_json(c: &Change) -> Value {
    let kind = match (&c.left, &c.right) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        _ => "changed",
    };
    json!({"path": c.path, "change": kind, "left": c.left, "right": c.right})
}

fn object_options(headers: &HeaderMap) -> ObjectOptions {
    ObjectOptions {
        content_type: headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        metadata: headers
            .iter()
            .filter_map(|(k, v)| {
                let key = k.as_str().strip_prefix(META_PREFIX)?;
                Some((key.to_owned(), v.to_str().ok()?.to_owned()))
            })
            .collect(),
    }
}

fn body_stream(
    body: Body,
) -> impl futures::Stream<Item = std::io::Result<bytes::Bytes>> + Unpin + Send {
    body.into_data_stream().map_err(std::io::Error::other)
}

/// An object body under the size limit (design 0014). A declared
/// `Content-Length` over the limit is refused before reading; otherwise the
/// stream fails once it passes the limit, which aborts the upload, and the
/// returned flag tells the handler to answer `413`.
fn object_body(
    body: Body,
    headers: &HeaderMap,
    limits: BodyLimits,
) -> ApiResult<(
    impl futures::Stream<Item = std::io::Result<bytes::Bytes>> + Unpin + Send,
    Arc<std::sync::atomic::AtomicBool>,
)> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let max = limits.object.unwrap_or(u64::MAX);
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max) {
        return Err(too_large("object", max));
    }
    let over = Arc::new(AtomicBool::new(false));
    let flag = over.clone();
    let mut seen = 0u64;
    let stream = body_stream(body).and_then(move |chunk| {
        seen += chunk.len() as u64;
        let res = if seen > max {
            flag.store(true, Ordering::Relaxed);
            Err(std::io::Error::other("the object is over the size limit"))
        } else {
            Ok(chunk)
        };
        futures::future::ready(res)
    });
    Ok((stream, over))
}

/// After an upload: `413` if the body passed the limit, else its result.
fn upload_result<T>(
    res: Result<T, Error>,
    over: &std::sync::atomic::AtomicBool,
    limits: BodyLimits,
) -> ApiResult<T> {
    if over.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(too_large("object", limits.object.unwrap_or(u64::MAX)));
    }
    Ok(res?)
}

/// axum answers an oversized JSON or form body with a plain-text `413`;
/// make it a problem document like every other error.
async fn problem_for_too_large(
    State(limits): State<BodyLimits>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let resp = next.run(req).await;
    let problem = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"application/problem+json"));
    if resp.status() == StatusCode::PAYLOAD_TOO_LARGE && !problem {
        return too_large("request body", limits.json as u64).into_response();
    }
    resp
}

/// A missing object (as opposed to a missing repository, branch or ref).
fn object_not_found(reference: &str, path: &str) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "object-not-found",
        format!("no object at {reference}:{path}"),
    )
}

fn created(v: Value) -> Response {
    (StatusCode::CREATED, Json(v)).into_response()
}

async fn openapi_json() -> Response {
    static DOC: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    (
        [(header::CONTENT_TYPE, "application/json")],
        DOC.get_or_init(crate::openapi::json).clone(),
    )
        .into_response()
}

// ---- probes ------------------------------------------------------------------

async fn readyz(State(s): State<Arc<AppState>>) -> Response {
    match s.catalog.ping().await {
        Ok(()) => (StatusCode::OK, "ready").into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("storage unreachable: {e}"),
        )
            .into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/whoami",
    tag = "identity",
    operation_id = "whoami",
    summary = "The caller and their effective roles",
    responses((status = 200, description = "The caller", body = crate::openapi::Whoami))
)]
pub(crate) async fn whoami(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> ApiResult<Json<Value>> {
    let roles = match &s.auth {
        AuthMode::None => vec![("*".to_owned(), Role::Admin)],
        AuthMode::Enforced(a) => a.access.bindings_for(&p).await?,
    };
    let roles: Vec<Value> = roles
        .into_iter()
        .map(|(scope, role)| json!({"scope": scope, "role": role}))
        .collect();
    Ok(Json(
        json!({"name": p.name, "admin": p.admin, "kind": p.kind, "groups": p.groups, "roles": roles}),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/signing-keys",
    tag = "identity",
    operation_id = "signing_keys",
    summary = "The key commits are signed with, and the public keys whose signatures are trusted (ADR 0009)",
    responses((status = 200, description = "Keys", body = crate::openapi::SigningKeys))
)]
pub(crate) async fn signing_keys(State(s): State<Arc<AppState>>) -> Json<Value> {
    let trusted: Vec<Value> = s
        .catalog
        .trusted_keys()
        .keys()
        .map(|k| json!({"key": k.id(), "alg": "ed25519", "public_key": k.to_pem()}))
        .collect();
    Json(json!({"signing_key": s.catalog.signing_key_id(), "trusted": trusted}))
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuditQuery {
    /// Lower time bound: relative (`24h`, `30m`, `7d`), `YYYY-MM-DD`, or Unix ms.
    since: Option<String>,
    /// Filter to events concerning this repository.
    repo: Option<String>,
    /// Filter to one event kind (`ref`, `request` or `admin`).
    kind: Option<String>,
    /// Maximum most-recent matching events returned (default 200, max 5000).
    limit: Option<usize>,
}

#[utoipa::path(
    get,
    path = "/api/v1/audit",
    tag = "audit",
    operation_id = "get_audit",
    summary = "Read events from the object-storage audit sink (global admins; design 0012)",
    params(AuditQuery),
    responses((status = 200, description = "Audit events ordered chronologically", body = crate::openapi::AuditLogPage))
)]
pub(crate) async fn get_audit(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(audit): Extension<Arc<crate::audit::Audit>>,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<Value>> {
    require_global_admin(&s, &p).await?;
    if let Some(k) = q.kind.as_deref()
        && !matches!(k, "ref" | "request" | "admin")
    {
        return Err(ApiError::invalid(format!(
            "audit kind must be ref, request or admin, got {k:?}"
        )));
    }
    let limit = q.limit.unwrap_or(200);
    if !(1..=5_000).contains(&limit) {
        return Err(ApiError::invalid(format!(
            "audit limit must be between 1 and 5000, got {limit}"
        )));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let since_ms = q
        .since
        .as_deref()
        .map(|spec| ledge_rs_core::parse_since_ms(spec, now))
        .transpose()?;
    let (storage_enabled, events) = audit
        .query(&ledge_rs_core::AuditFilter {
            since_ms,
            repo: q.repo,
            kind: q.kind,
            limit,
        })
        .await?;
    Ok(Json(
        json!({"storage_enabled": storage_enabled, "events": events}),
    ))
}

// ---- principals (admin only) -----------------------------------------------------

fn authenticator(s: &AppState) -> ApiResult<&crate::identity::Authenticator> {
    match &s.auth {
        AuthMode::Enforced(a) => Ok(a),
        AuthMode::None => Err(ApiError::invalid(
            "principals require authentication to be enabled",
        )),
    }
}

fn principal_json(p: &crate::principals::ServicePrincipal) -> Value {
    json!({
        "name": p.name,
        "admin": p.admin,
        "created_ms": p.created_ms,
        "keys": p.keys.iter().map(|k| json!({"id": k.id, "created_ms": k.created_ms})).collect::<Vec<_>>(),
    })
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreatePrincipal {
    name: String,
    #[serde(default)]
    admin: bool,
}

#[utoipa::path(
    get,
    path = "/api/v1/principals",
    tag = "principals",
    operation_id = "list_principals",
    summary = "List service principals (global admins)",
    responses((status = 200, description = "Principals (secrets are never listed)", body = Vec<crate::openapi::PrincipalInfo>))
)]
pub(crate) async fn list_principals(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> ApiResult<Json<Value>> {
    require_global_admin(&s, &p).await?;
    let all = authenticator(&s)?.principals.list().await?;
    Ok(Json(json!(
        all.iter().map(principal_json).collect::<Vec<_>>()
    )))
}

#[utoipa::path(
    get,
    path = "/api/v1/principals/{name}",
    tag = "principals",
    operation_id = "get_principal",
    summary = "One service principal (global admins)",
    params(("name" = String, Path, description = "Principal name")),
    responses((status = 200, description = "The principal", body = crate::openapi::PrincipalInfo))
)]
pub(crate) async fn get_principal(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    require_global_admin(&s, &p).await?;
    Ok(Json(principal_json(
        &authenticator(&s)?.principals.get(&name).await?,
    )))
}

#[utoipa::path(
    post,
    path = "/api/v1/principals",
    tag = "principals",
    operation_id = "create_principal",
    summary = "Create a service principal (global admins)",
    request_body = CreatePrincipal,
    responses((status = 201, description = "Created", body = crate::openapi::PrincipalInfo))
)]
pub(crate) async fn create_principal(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Json(b): Json<CreatePrincipal>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let sp = authenticator(&s)?
        .principals
        .create(&b.name, b.admin)
        .await?;
    tracing::info!(by = %p.name, principal = %sp.name, admin = sp.admin, "principal created");
    let body = principal_json(&sp);
    Ok(crate::audit::with_admin_notice(
        created(body),
        sp.name,
        Some(json!({"admin": sp.admin})),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v1/principals/{name}",
    tag = "principals",
    operation_id = "delete_principal",
    summary = "Delete a service principal and its keys (global admins)",
    params(("name" = String, Path, description = "Principal name")),
    responses((status = 204, description = "Deleted"))
)]
pub(crate) async fn delete_principal(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let a = authenticator(&s)?;
    let ids = a.principals.delete(&name).await?;
    a.forget_keys(&ids);
    tracing::info!(by = %p.name, principal = %name, "principal deleted");
    Ok(crate::audit::with_admin_notice(
        StatusCode::NO_CONTENT,
        name,
        Some(json!({"revoked_keys": ids.len()})),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v1/principals/{name}/keys",
    tag = "principals",
    operation_id = "create_key",
    summary = "Create an access key; the secret is returned once (global admins)",
    params(("name" = String, Path, description = "Principal name")),
    responses((status = 201, description = "The new key", body = crate::openapi::NewKey))
)]
pub(crate) async fn create_key(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let k = authenticator(&s)?.principals.create_key(&name).await?;
    tracing::info!(by = %p.name, principal = %name, key = %k.access_key_id, "access key created");
    let key_id = k.access_key_id.clone();
    Ok(crate::audit::with_admin_notice(
        created(json!({"access_key_id": k.access_key_id, "secret": k.secret})),
        name,
        Some(json!({"access_key_id": key_id})),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v1/principals/{name}/keys/{id}",
    tag = "principals",
    operation_id = "delete_key",
    summary = "Revoke an access key (global admins)",
    params(("name" = String, Path, description = "Principal name"), ("id" = String, Path, description = "Access key id")),
    responses((status = 204, description = "Revoked"))
)]
pub(crate) async fn delete_key(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((name, id)): Path<(String, String)>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let a = authenticator(&s)?;
    a.principals.delete_key(&name, &id).await?;
    a.forget_keys(std::slice::from_ref(&id));
    tracing::info!(by = %p.name, principal = %name, key = %id, "access key revoked");
    Ok(crate::audit::with_admin_notice(
        StatusCode::NO_CONTENT,
        name,
        Some(json!({"access_key_id": id})),
    ))
}

// ---- role bindings (global admins) ----------------------------------------------------

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    subject: Subject,
    role: Role,
    #[serde(default = "global_scope")]
    scope: String,
}

fn global_scope() -> String {
    "*".into()
}

fn access_of(s: &AppState) -> ApiResult<&crate::access::Access> {
    match &s.auth {
        AuthMode::Enforced(a) => Ok(&a.access),
        AuthMode::None => Err(ApiError::invalid(
            "role bindings require authentication to be enabled",
        )),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/access",
    tag = "access",
    operation_id = "list_access",
    summary = "List role bindings (global admins)",
    responses((status = 200, description = "Bindings", body = Vec<Binding>))
)]
pub(crate) async fn list_access(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> ApiResult<Json<Vec<Binding>>> {
    require_global_admin(&s, &p).await?;
    Ok(Json(access_of(&s)?.list().await?))
}

fn subject_label(s: &Subject) -> String {
    let kind = match s.kind {
        crate::access::SubjectKind::User => "user",
        crate::access::SubjectKind::Group => "group",
        crate::access::SubjectKind::Service => "service",
    };
    format!("{kind}:{}", s.name)
}

#[utoipa::path(
    post,
    path = "/api/v1/access",
    tag = "access",
    operation_id = "grant_access",
    summary = "Grant a role to a subject at a scope (global admins); idempotent",
    request_body = Grant,
    responses((status = 201, description = "The binding (the existing one if identical)", body = Binding))
)]
pub(crate) async fn grant_access(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Json(b): Json<Grant>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let binding = access_of(&s)?
        .grant(b.subject, b.role, &b.scope, &p.name)
        .await?;
    tracing::info!(by = %p.name, id = %binding.id, subject = ?binding.subject, role = binding.role.as_str(), scope = %binding.scope, "role granted");
    let subj = subject_label(&binding.subject);
    let details = json!({"id": binding.id, "role": binding.role, "scope": binding.scope});
    Ok(crate::audit::with_admin_notice(
        created(json!(binding)),
        subj,
        Some(details),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v1/access/{id}",
    tag = "access",
    operation_id = "revoke_access",
    summary = "Revoke a role binding (global admins)",
    params(("id" = String, Path, description = "Binding id")),
    responses((status = 204, description = "Revoked"))
)]
pub(crate) async fn revoke_access(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let b = access_of(&s)?.revoke(&id).await?;
    tracing::info!(by = %p.name, id = %b.id, subject = ?b.subject, role = b.role.as_str(), scope = %b.scope, "role revoked");
    Ok(crate::audit::with_admin_notice(
        StatusCode::NO_CONTENT,
        subject_label(&b.subject),
        Some(json!({"id": b.id, "role": b.role, "scope": b.scope})),
    ))
}

// ---- repositories --------------------------------------------------------------

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRepo {
    name: String,
    #[serde(default = "default_branch")]
    default_branch: String,
}

fn default_branch() -> String {
    "main".into()
}

async fn repo_info(name: &str, r: &Repository) -> ApiResult<Value> {
    Ok(json!({
        "name": name,
        "default_branch": r.config().default_branch,
        "created_ms": r.config().created_ms,
        "protected_branches": r.protected_branches().await?,
    }))
}

#[utoipa::path(
    get,
    path = "/api/v1/repos",
    tag = "repositories",
    operation_id = "list_repos",
    summary = "Repositories the caller can read",
    responses((status = 200, description = "Repository names, sorted", body = Vec<String>))
)]
pub(crate) async fn list_repos(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> ApiResult<Json<Value>> {
    let mut visible = Vec::new();
    for name in s.catalog.list().await? {
        if role_in(&s, &p, &name).await?.is_some() {
            visible.push(name);
        }
    }
    Ok(Json(json!(visible)))
}

#[utoipa::path(
    post,
    path = "/api/v1/repos",
    tag = "repositories",
    operation_id = "create_repo",
    summary = "Create a repository (needs `admin` on a scope matching the name)",
    request_body = CreateRepo,
    responses((status = 201, description = "Created", body = crate::openapi::RepoInfo))
)]
pub(crate) async fn create_repo(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Json(b): Json<CreateRepo>,
) -> ApiResult<Response> {
    // `admin` on a scope matching the new name; 403 (not 404): nothing exists yet.
    if role_in(&s, &p, &b.name).await? != Some(Role::Admin) {
        return Err(ApiError::forbidden(format!(
            "{} may not create repository {}: needs admin on a matching scope",
            p.name, b.name
        )));
    }
    let r = s.catalog.create(&b.name, &b.default_branch).await?;
    let info = repo_info(&b.name, &r).await?;
    Ok(crate::audit::with_admin_notice(
        created(info),
        b.name,
        Some(json!({"default_branch": b.default_branch})),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}",
    tag = "repositories",
    operation_id = "get_repo",
    summary = "One repository (`reader`)",
    params(("repo" = String, Path, description = "Repository name")),
    responses((status = 200, description = "The repository", body = crate::openapi::RepoInfo))
)]
pub(crate) async fn get_repo(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let r = s.catalog.get(&repo).await?;
    Ok(Json(repo_info(&repo, &r).await?))
}

#[utoipa::path(
    delete,
    path = "/api/v1/repos/{repo}",
    tag = "repositories",
    operation_id = "delete_repo",
    summary = "Delete a repository and all its data (`admin`)",
    params(("repo" = String, Path, description = "Repository name")),
    responses((status = 204, description = "Deleted"))
)]
pub(crate) async fn delete_repo(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Admin).await?;
    s.catalog.delete(&repo).await?;
    Ok(crate::audit::with_admin_notice(
        StatusCode::NO_CONTENT,
        repo,
        None,
    ))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    protected_branches: Vec<String>,
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/settings",
    tag = "repositories",
    operation_id = "get_settings",
    summary = "Repository settings (`reader`)",
    params(("repo" = String, Path, description = "Repository name")),
    responses((status = 200, description = "Settings", body = crate::openapi::Settings))
)]
pub(crate) async fn get_settings(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let r = s.catalog.get(&repo).await?;
    Ok(Json(
        json!({"protected_branches": r.protected_branches().await?}),
    ))
}

#[utoipa::path(
    put,
    path = "/api/v1/repos/{repo}/settings",
    tag = "repositories",
    operation_id = "put_settings",
    summary = "Replace repository settings (`admin`)",
    params(("repo" = String, Path, description = "Repository name")),
    request_body = Settings,
    responses((status = 200, description = "The new settings", body = crate::openapi::Settings))
)]
pub(crate) async fn put_settings(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Json(b): Json<Settings>,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Admin).await?;
    let r = s.catalog.get(&repo).await?;
    r.set_protected_branches(b.protected_branches).await?;
    let protected = r.protected_branches().await?;
    Ok(crate::audit::with_admin_notice(
        Json(json!({"protected_branches": protected})),
        repo,
        Some(json!({"protected_branches": protected})),
    ))
}

// ---- branches and tags ----------------------------------------------------------

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateBranch {
    name: String,
    start: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/branches",
    tag = "branches",
    operation_id = "list_branches",
    summary = "Branches and their heads (`reader`)",
    params(("repo" = String, Path, description = "Repository name")),
    responses((status = 200, description = "Branches, sorted", body = Vec<crate::openapi::NamedRef>))
)]
pub(crate) async fn list_branches(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let r = s.catalog.get(&repo).await?;
    let mut out = Vec::new();
    for name in r.branches().await? {
        if let Ok(st) = r.branch_state(&name).await {
            out.push(json!({"name": name, "commit": st.commit.to_string()}));
        }
    }
    Ok(Json(json!(out)))
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches",
    tag = "branches",
    operation_id = "create_branch",
    summary = "Create a branch (`writer`)",
    params(("repo" = String, Path, description = "Repository name")),
    request_body = CreateBranch,
    responses((status = 201, description = "Created", body = crate::openapi::NamedRef))
)]
pub(crate) async fn create_branch(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Json(b): Json<CreateBranch>,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Writer).await?;
    let r = repo_as(&s, &repo, &p, None).await?;
    let start = b.start.unwrap_or_else(|| r.config().default_branch.clone());
    let c = r.create_branch(&b.name, &start).await?;
    Ok(created(json!({"name": b.name, "commit": c.to_string()})))
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/branches/{branch}",
    tag = "branches",
    operation_id = "get_branch",
    summary = "One branch (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    responses((status = 200, description = "The branch", body = crate::openapi::BranchInfo))
)]
pub(crate) async fn get_branch(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let r = s.catalog.get(&repo).await?;
    let st = r.branch_state(&branch).await?;
    Ok(Json(json!({
        "name": branch,
        "commit": st.commit.to_string(),
        "protected": r.is_protected(&branch).await?,
    })))
}

#[utoipa::path(
    delete,
    path = "/api/v1/repos/{repo}/branches/{branch}",
    tag = "branches",
    operation_id = "delete_branch",
    summary = "Delete a branch and its uncommitted changes (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    responses((status = 204, description = "Deleted"))
)]
pub(crate) async fn delete_branch(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    repo_as(&s, &repo, &p, None)
        .await?
        .delete_branch(&branch)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateTag {
    name: String,
    #[serde(rename = "ref")]
    reference: String,
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/tags",
    tag = "tags",
    operation_id = "list_tags",
    summary = "Tags (`reader`)",
    params(("repo" = String, Path, description = "Repository name")),
    responses((status = 200, description = "Tags, sorted", body = Vec<crate::openapi::NamedRef>))
)]
pub(crate) async fn list_tags(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let tags = s.catalog.get(&repo).await?.tags().await?;
    Ok(Json(json!(
        tags.into_iter()
            .map(|(n, c)| json!({"name": n, "commit": c.to_string()}))
            .collect::<Vec<_>>()
    )))
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/tags",
    tag = "tags",
    operation_id = "create_tag",
    summary = "Create a tag (`writer`)",
    params(("repo" = String, Path, description = "Repository name")),
    request_body = CreateTag,
    responses((status = 201, description = "Created", body = crate::openapi::NamedRef))
)]
pub(crate) async fn create_tag(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Json(b): Json<CreateTag>,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Writer).await?;
    let c = s
        .catalog
        .get(&repo)
        .await?
        .create_tag(&b.name, &b.reference)
        .await?;
    Ok(created(json!({"name": b.name, "commit": c.to_string()})))
}

#[utoipa::path(
    delete,
    path = "/api/v1/repos/{repo}/tags/{tag}",
    tag = "tags",
    operation_id = "delete_tag",
    summary = "Delete a tag (`maintainer`)",
    params(("repo" = String, Path, description = "Repository name"), ("tag" = String, Path, description = "Tag name")),
    responses((status = 204, description = "Deleted"))
)]
pub(crate) async fn delete_tag(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, tag)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    need(&s, &p, &repo, Role::Maintainer).await?;
    repo_as(&s, &repo, &p, None).await?.delete_tag(&tag).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- objects ---------------------------------------------------------------------

#[utoipa::path(
    put,
    path = "/api/v1/repos/{repo}/branches/{branch}/objects/{path}",
    tag = "branches",
    operation_id = "put_object",
    summary = "Write an object on a branch, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name"), ("path" = String, Path, description = "Object path (may contain `/`)"), ("content-type" = Option<String>, Header, description = "Stored as the object's content type"), ("x-ledge-meta-*" = Option<String>, Header, description = "User metadata: each `x-ledge-meta-<key>` header becomes metadata `<key>`")),
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The object bytes (streamed)"),
    responses((status = 201, description = "Written", body = crate::openapi::PathEntry))
)]
pub(crate) async fn put_object(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch, path)): Path<(String, String, String)>,
    Extension(limits): Extension<BodyLimits>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let r = repo_as(&s, &repo, &p, None).await?;
    let (stream, over) = object_body(body, &headers, limits)?;
    let res = r
        .put_stream(&branch, &path, stream, &object_options(&headers))
        .await;
    let e = upload_result(res, &over, limits)?;
    Ok(created(json!({"path": path, "entry": e})))
}

#[utoipa::path(
    delete,
    path = "/api/v1/repos/{repo}/branches/{branch}/objects/{path}",
    tag = "branches",
    operation_id = "delete_object",
    summary = "Delete an object on a branch, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name"), ("path" = String, Path, description = "Object path (may contain `/`)")),
    responses((status = 204, description = "Deleted"))
)]
pub(crate) async fn delete_object(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch, path)): Path<(String, String, String)>,
) -> ApiResult<StatusCode> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    repo_as(&s, &repo, &p, None)
        .await?
        .delete(&branch, &path)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct PrefixQuery {
    /// Directory to delete (a trailing `/` is optional; the root is refused).
    prefix: String,
}

#[utoipa::path(
    delete,
    path = "/api/v1/repos/{repo}/branches/{branch}/objects",
    tag = "branches",
    operation_id = "delete_prefix",
    summary = "Delete every object under a directory, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name"), PrefixQuery),
    responses((status = 200, description = "How many paths were deleted (0 if none)", body = crate::openapi::Count))
)]
pub(crate) async fn delete_prefix(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
    Query(q): Query<PrefixQuery>,
) -> ApiResult<Json<Value>> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let n = repo_as(&s, &repo, &p, None)
        .await?
        .delete_prefix(&branch, &q.prefix)
        .await?;
    Ok(Json(json!({"count": n})))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CopyBody {
    /// Source path (a directory with `recursive`).
    from: String,
    /// Destination path (a directory with `recursive`).
    to: String,
    /// Read the source at this ref expression (default: the branch itself).
    source_ref: Option<String>,
    /// Copy every path under `from/` to `to/`.
    #[serde(default)]
    recursive: bool,
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches/{branch}/copy",
    tag = "branches",
    operation_id = "copy",
    summary = "Copy paths without copying bytes, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    request_body = CopyBody,
    responses((status = 200, description = "How many paths were copied", body = crate::openapi::Count))
)]
pub(crate) async fn copy(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<CopyBody>,
) -> ApiResult<Json<Value>> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let opts = CopyOptions {
        source_ref: b.source_ref,
        recursive: b.recursive,
    };
    let n = repo_as(&s, &repo, &p, None)
        .await?
        .copy(&branch, &b.from, &b.to, &opts)
        .await?;
    Ok(Json(json!({"count": n})))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveBody {
    /// Source path (a directory with `recursive`).
    from: String,
    /// Destination path (a directory with `recursive`).
    to: String,
    /// Move every path under `from/` to `to/`.
    #[serde(default)]
    recursive: bool,
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches/{branch}/move",
    tag = "branches",
    operation_id = "move",
    summary = "Move (rename) paths without copying bytes, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    request_body = MoveBody,
    responses((status = 200, description = "How many paths were moved", body = crate::openapi::Count))
)]
pub(crate) async fn move_paths(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<MoveBody>,
) -> ApiResult<Json<Value>> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let n = repo_as(&s, &repo, &p, None)
        .await?
        .rename(&branch, &b.from, &b.to, b.recursive)
        .await?;
    Ok(Json(json!({"count": n})))
}

fn entry_headers(e: &Entry) -> HeaderMap {
    let mut h = HeaderMap::new();
    let ct = e
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    if let Ok(v) = HeaderValue::from_str(ct) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(e.size));
    if let Ok(v) = HeaderValue::from_str(&format!("\"{}\"", e.checksum)) {
        h.insert(header::ETAG, v);
    }
    for (k, v) in &e.metadata {
        if let (Ok(name), Ok(val)) = (
            HeaderName::try_from(format!("{META_PREFIX}{}", k.to_ascii_lowercase())),
            HeaderValue::from_str(v),
        ) {
            h.insert(name, val);
        }
    }
    h
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/refs/{reference}/objects/{path}",
    tag = "history",
    operation_id = "get_object",
    summary = "Read an object, or a byte range of it (`reader`)",
    params(
        ("repo" = String, Path, description = "Repository name"),
        ("reference" = String, Path, description = "Ref expression: branch, tag, commit id or unique prefix, `main~2`, `main^2`"),
        ("path" = String, Path, description = "Object path (may contain `/`)"),
        ("range" = Option<String>, Header, description = "One byte range (RFC 9110): `bytes=a-b`, `bytes=a-` or `bytes=-n`. Several ranges, or a malformed header, are ignored (the whole object is returned)"),
        ("if-range" = Option<String>, Header, description = "Apply `Range` only if the object's `ETag` still matches"),
    ),
    responses(
        (status = 200, description = "The bytes, with `Content-Type`, `ETag` (checksum), `Accept-Ranges: bytes` and `x-ledge-meta-*` headers", body = Vec<u8>, content_type = "application/octet-stream"),
        (status = 206, description = "The requested byte range, with `Content-Range`", body = Vec<u8>, content_type = "application/octet-stream"),
        (status = 416, description = "The range starts at or past the end of the object (`range-not-satisfiable`; `Content-Range: bytes */<size>`)", body = crate::openapi::Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn get_object(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, reference, path)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Reader).await?;
    let r = s.catalog.get(&repo).await?;
    let range = headers.get(header::RANGE).and_then(parse_range);
    let Some(range) = range else {
        let (entry, stream) = r
            .read_stream(&reference, &path)
            .await?
            .ok_or_else(|| object_not_found(&reference, &path))?;
        let mut h = entry_headers(&entry);
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        return Ok((h, Body::from_stream(stream)).into_response());
    };
    // If-Range: serve the range only if the object is still the one the
    // client saw; otherwise the whole (new) object.
    if let Some(want) = headers.get(header::IF_RANGE) {
        let current = r
            .stat(&reference, &path)
            .await?
            .ok_or_else(|| object_not_found(&reference, &path))?;
        if want.as_bytes() != format!("\"{}\"", current.checksum).as_bytes() {
            let (entry, stream) = r
                .read_stream(&reference, &path)
                .await?
                .ok_or_else(|| object_not_found(&reference, &path))?;
            let mut h = entry_headers(&entry);
            h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            return Ok((h, Body::from_stream(stream)).into_response());
        }
    }
    let (entry, got, stream) = match r.read_range(&reference, &path, range).await {
        Ok(Some(x)) => x,
        Ok(None) => return Err(object_not_found(&reference, &path)),
        Err(e @ Error::RangeNotSatisfiable { size }) => {
            let mut resp = ApiError::from(e).into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{size}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return Ok(resp);
        }
        Err(e) => return Err(e.into()),
    };
    let mut h = entry_headers(&entry);
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from(got.end - got.start),
    );
    if let Ok(v) = HeaderValue::from_str(&format!(
        "bytes {}-{}/{}",
        got.start,
        got.end - 1,
        entry.size
    )) {
        h.insert(header::CONTENT_RANGE, v);
    }
    Ok((StatusCode::PARTIAL_CONTENT, h, Body::from_stream(stream)).into_response())
}

/// One byte range from a `Range` header (RFC 9110), end exclusive. `None`
/// for anything else (several ranges, other units, malformed): the server
/// then returns the whole object, as RFC 9110 allows.
fn parse_range(v: &HeaderValue) -> Option<ByteRange> {
    let spec = v.to_str().ok()?.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    match (a.is_empty(), b.is_empty()) {
        (true, false) => Some(ByteRange::Suffix(b.parse().ok()?)),
        (false, true) => Some(ByteRange::From(a.parse().ok()?)),
        (false, false) => {
            let (start, last): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
            (last >= start).then(|| ByteRange::Bounded {
                start,
                end: last.saturating_add(1),
            })
        }
        (true, true) => None,
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/refs/{reference}/stat/{path}",
    tag = "history",
    operation_id = "stat",
    summary = "An object's entry, without the bytes (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("reference" = String, Path, description = "Ref expression: branch, tag, commit id or unique prefix, `main~2`, `main^2`"), ("path" = String, Path, description = "Object path (may contain `/`)")),
    responses((status = 200, description = "The entry", body = crate::openapi::PathEntry))
)]
pub(crate) async fn stat(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, reference, path)): Path<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let e = s
        .catalog
        .get(&repo)
        .await?
        .stat(&reference, &path)
        .await?
        .ok_or_else(|| object_not_found(&reference, &path))?;
    Ok(Json(json!({"path": path, "entry": e})))
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/uploads",
    tag = "branches",
    operation_id = "upload",
    summary = "Upload bytes for a later commit with `changes` (`writer`)",
    params(("repo" = String, Path, description = "Repository name"), ("content-type" = Option<String>, Header, description = "Stored as the object's content type"), ("x-ledge-meta-*" = Option<String>, Header, description = "User metadata: each `x-ledge-meta-<key>` header becomes metadata `<key>`")),
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The object bytes (streamed)"),
    responses((status = 201, description = "The entry to reference in `changes`", body = crate::openapi::Uploaded))
)]
pub(crate) async fn upload(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Extension(limits): Extension<BodyLimits>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Writer).await?;
    let r = s.catalog.get(&repo).await?;
    let (stream, over) = object_body(body, &headers, limits)?;
    let res = r.upload_stream(stream, &object_options(&headers)).await;
    let e = upload_result(res, &over, limits)?;
    Ok(created(json!({"entry": e})))
}

// ---- history and inspection ---------------------------------------------------------

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/refs/{reference}",
    tag = "history",
    operation_id = "rev_parse",
    summary = "Resolve a ref expression to a commit (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("reference" = String, Path, description = "Ref expression: branch, tag, commit id or unique prefix, `main~2`, `main^2`")),
    responses((status = 200, description = "The commit", body = crate::openapi::ResolvedRef))
)]
pub(crate) async fn rev_parse(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, reference)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let c = s.catalog.get(&repo).await?.resolve(&reference).await?;
    Ok(Json(json!({"ref": reference, "commit": c.to_string()})))
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/commits/{id}",
    tag = "history",
    operation_id = "show_commit",
    summary = "One commit (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("id" = String, Path, description = "Commit id, unique prefix or ref expression")),
    responses((status = 200, description = "The commit", body = crate::openapi::Commit))
)]
pub(crate) async fn show_commit(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let r = s.catalog.get(&repo).await?;
    let id = r.resolve(&id).await?;
    Ok(Json(commit_json(id, &r.commit_info(id).await?)))
}

/// Log query: pagination, and an optional path filter.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct LogQuery {
    /// Page size (default 50, at most 1000).
    limit: Option<usize>,
    /// Cursor: the `next` value of the previous page.
    after: Option<String>,
    /// Only commits that changed this path: a file, and the directory
    /// `path/` (like a git pathspec); with a trailing `/`, only the directory.
    path: Option<String>,
}

/// Commits a filtered log page examines at most. A page may hold fewer than
/// `limit` commits (even none) and still have a `next` cursor.
const HISTORY_SCAN: usize = 10_000;

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/refs/{reference}/log",
    tag = "history",
    operation_id = "log",
    summary = "First-parent history, newest first, paginated; optionally only the commits that changed a path (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("reference" = String, Path, description = "Ref expression: branch, tag, commit id or unique prefix, `main~2`, `main^2`"), LogQuery),
    responses((status = 200, description = "A page of commits", body = crate::openapi::LogPage))
)]
pub(crate) async fn log(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, reference)): Path<(String, String)>,
    Query(q): Query<LogQuery>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let r = s.catalog.get(&repo).await?;
    let limit = q.limit.unwrap_or(50).clamp(1, 1000);
    // Cursor: continue from the first parent of the last commit examined.
    let start = match &q.after {
        Some(after) => format!("{after}~1"),
        None => reference.clone(),
    };
    let past_root = |e: &Error| q.after.is_some() && matches!(e, Error::NotFound(_));
    let (commits, next) = if let Some(path) = &q.path {
        match r.history_page(&start, path, limit, HISTORY_SCAN).await {
            Ok(page) => (page.commits, page.next.map(|id| id.to_string())),
            Err(e) if past_root(&e) => (Vec::new(), None),
            Err(e) => return Err(e.into()),
        }
    } else {
        let commits = match r.log(&start, limit + 1).await {
            Ok(c) => c,
            Err(e) if past_root(&e) => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let next = if commits.len() > limit {
            commits.get(limit - 1).map(|(id, _)| id.to_string())
        } else {
            None
        };
        (commits.into_iter().take(limit).collect(), next)
    };
    let page: Vec<Value> = commits.iter().map(|(id, c)| commit_json(*id, c)).collect();
    Ok(Json(json!({"commits": page, "next": next})))
}

/// Tree listing: pagination, a prefix, and an optional delimiter.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct TreeQuery {
    limit: Option<usize>,
    after: Option<String>,
    #[serde(default)]
    prefix: String,
    /// `/`: list one directory (`prefix`): files directly in it in `entries`,
    /// sub-directories in `prefixes`. Without it, the listing is recursive.
    delimiter: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/refs/{reference}/tree",
    tag = "history",
    operation_id = "tree",
    summary = "Objects under a prefix, or one directory with `delimiter=/`, paginated; branches include uncommitted changes (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("reference" = String, Path, description = "Ref expression: branch, tag, commit id or unique prefix, `main~2`, `main^2`"), TreeQuery),
    responses((status = 200, description = "A page of entries", body = crate::openapi::TreePage))
)]
pub(crate) async fn tree(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, reference)): Path<(String, String)>,
    Query(q): Query<TreeQuery>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let r = s.catalog.get(&repo).await?;
    let limit = q.limit.unwrap_or(1000).clamp(1, 10_000);
    match q.delimiter.as_deref() {
        None | Some("") => {}
        Some("/") => {
            let l = r
                .list_dir(&reference, &q.prefix, q.after.as_deref(), limit)
                .await?;
            let entries: Vec<Value> = l
                .entries
                .into_iter()
                .map(|(p, e)| json!({"path": p, "entry": e}))
                .collect();
            return Ok(Json(
                json!({"entries": entries, "prefixes": l.prefixes, "next": l.next}),
            ));
        }
        Some(other) => {
            return Err(ApiError::invalid(format!(
                "delimiter {other:?} (only \"/\" is supported)"
            )));
        }
    }
    let all = r.list(&reference, &q.prefix).await?;
    let mut rest = all
        .into_iter()
        .filter(|(p, _)| q.after.as_ref().is_none_or(|a| p > a))
        .peekable();
    let page: Vec<(String, Entry)> = rest.by_ref().take(limit).collect();
    let next = if rest.peek().is_some() {
        page.last().map(|(p, _)| p.clone())
    } else {
        None
    };
    let entries: Vec<Value> = page
        .into_iter()
        .map(|(p, e)| json!({"path": p, "entry": e}))
        .collect();
    Ok(Json(
        json!({"entries": entries, "prefixes": Vec::<String>::new(), "next": next}),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/refs/{reference}/verify",
    tag = "history",
    operation_id = "verify",
    summary = "Check the commit signatures in a ref's history against the server's trusted keys (`reader`; ADR 0009)",
    params(("repo" = String, Path, description = "Repository name"), ("reference" = String, Path, description = "Ref expression")),
    responses((status = 200, description = "Report (problems is empty when all is well)", body = crate::openapi::SignatureReport))
)]
pub(crate) async fn verify(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, reference)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let rep = s
        .catalog
        .get(&repo)
        .await?
        .verify_signatures(&reference)
        .await?;
    Ok(Json(signature_report_json(&rep)))
}

pub(crate) fn signature_report_json(rep: &ledge_rs_core::SignatureReport) -> Value {
    let problems: Vec<Value> = rep
        .problems
        .iter()
        .map(|p| json!({"commit": p.commit.to_string(), "kind": p.kind, "detail": p.detail}))
        .collect();
    json!({
        "commits": rep.commits, "signed": rep.signed, "verified": rep.verified,
        "trusted_keys": rep.trusted_keys, "problems": problems,
    })
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/branches/{branch}/status",
    tag = "branches",
    operation_id = "status",
    summary = "Uncommitted changes on a branch (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    responses((status = 200, description = "Changes", body = Vec<crate::openapi::Change>))
)]
pub(crate) async fn status(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let changes = s.catalog.get(&repo).await?.uncommitted(&branch).await?;
    Ok(Json(json!(
        changes.iter().map(change_json).collect::<Vec<_>>()
    )))
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/compare/{spec}",
    tag = "history",
    operation_id = "compare",
    summary = "Committed differences between two refs (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("spec" = String, Path, description = "`<base>...<head>`: two ref expressions")),
    responses((status = 200, description = "Changes, sorted by path", body = Vec<crate::openapi::Change>))
)]
pub(crate) async fn compare(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, spec)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let (base, head) = spec
        .split_once("...")
        .ok_or_else(|| ApiError::invalid("compare spec must be <base>...<head>"))?;
    let changes = s.catalog.get(&repo).await?.diff(base, head).await?;
    Ok(Json(json!(
        changes.iter().map(change_json).collect::<Vec<_>>()
    )))
}

// ---- operations that create commits -------------------------------------------------

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommitBody {
    message: String,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    author: Option<String>,
    /// Present: commit these entries directly (`commit_changes`), bypassing staging.
    /// Path -> entry (from `uploads`) to commit directly, bypassing staging; `null` deletes the path.
    #[schema(value_type = Option<BTreeMap<String, crate::openapi::Entry>>)]
    changes: Option<BTreeMap<String, Option<Entry>>>,
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches/{branch}/commits",
    tag = "branches",
    operation_id = "commit",
    summary = "Commit staged changes, or the given `changes` directly (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    request_body = CommitBody,
    responses((status = 201, description = "The new commit", body = crate::openapi::Commit))
)]
pub(crate) async fn commit(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<CommitBody>,
) -> ApiResult<Response> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let r = repo_as(&s, &repo, &p, b.author).await?;
    let id = match b.changes {
        Some(changes) => {
            r.commit_changes(&branch, changes, &b.message, b.metadata)
                .await?
        }
        None => r.commit(&branch, &b.message, b.metadata).await?,
    };
    Ok(created(commit_json(id, &r.commit_info(id).await?)))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeBody {
    source: String,
    #[serde(default)]
    strategy: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    author: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches/{branch}/merge",
    tag = "branches",
    operation_id = "merge",
    summary = "Merge `source` into this branch (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    request_body = MergeBody,
    responses((status = 201, description = "The merge commit", body = crate::openapi::Commit))
)]
pub(crate) async fn merge(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, dest)): Path<(String, String)>,
    Json(b): Json<MergeBody>,
) -> ApiResult<Response> {
    need_on_branch(&s, &p, &repo, &dest).await?;
    let strategy = match b.strategy.as_deref().unwrap_or("fail") {
        "fail" => MergeStrategy::Fail,
        "source-wins" => MergeStrategy::SourceWins,
        "dest-wins" => MergeStrategy::DestWins,
        other => return Err(ApiError::invalid(format!("unknown strategy {other:?}"))),
    };
    let r = repo_as(&s, &repo, &p, b.author).await?;
    let opts = MergeOptions {
        strategy,
        message: b.message,
        metadata: b.metadata,
    };
    let id = r.merge(&b.source, &dest, &opts).await?;
    Ok(created(commit_json(id, &r.commit_info(id).await?)))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResetBody {
    path: Option<String>,
    prefix: Option<String>,
    /// Move the branch to this ref and discard uncommitted changes.
    hard: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches/{branch}/reset",
    tag = "branches",
    operation_id = "reset",
    summary = "Discard uncommitted changes, or move the branch (`hard`) (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    request_body = ResetBody,
    responses((status = 200, description = "Done; `commit` is the new head after a hard reset", body = crate::openapi::ResetResult))
)]
pub(crate) async fn reset(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<ResetBody>,
) -> ApiResult<Json<Value>> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let r = repo_as(&s, &repo, &p, None).await?;
    match (b.hard, b.prefix, b.path) {
        (Some(to), None, None) => {
            let c = r.reset_hard(&branch, &to).await?;
            Ok(Json(json!({"commit": c.to_string()})))
        }
        (None, prefix, path) => {
            let scope = match (prefix, path) {
                (None, None) => ResetScope::All,
                (Some(p), None) => ResetScope::Prefix(p),
                (None, Some(p)) => ResetScope::Path(p),
                (Some(_), Some(_)) => {
                    return Err(ApiError::invalid("pass at most one of path, prefix"));
                }
            };
            r.reset(&branch, scope).await?;
            Ok(Json(json!({})))
        }
        _ => Err(ApiError::invalid(
            "`hard` cannot be combined with path or prefix",
        )),
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RevertBody {
    commit: String,
    parent: Option<usize>,
    author: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches/{branch}/revert",
    tag = "branches",
    operation_id = "revert",
    summary = "Commit the inverse of a commit (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    request_body = RevertBody,
    responses((status = 201, description = "The revert commit", body = crate::openapi::Commit))
)]
pub(crate) async fn revert(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<RevertBody>,
) -> ApiResult<Response> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let r = repo_as(&s, &repo, &p, b.author).await?;
    let id = r.revert(&branch, &b.commit, b.parent).await?;
    Ok(created(commit_json(id, &r.commit_info(id).await?)))
}

// ---- maintenance ---------------------------------------------------------------

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GcBody {
    #[serde(default = "default_grace")]
    grace_seconds: f64,
    #[serde(default = "default_true")]
    dry_run: bool,
}

fn default_grace() -> f64 {
    86_400.0
}

fn default_true() -> bool {
    true
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/gc",
    tag = "maintenance",
    operation_id = "gc",
    summary = "Garbage-collect unreferenced data and staging (`admin`); a dry run by default",
    params(("repo" = String, Path, description = "Repository name")),
    request_body = GcBody,
    responses((status = 200, description = "Report", body = crate::openapi::GcReport))
)]
pub(crate) async fn gc(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Json(b): Json<GcBody>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Admin).await?;
    let grace = Duration::try_from_secs_f64(b.grace_seconds)
        .map_err(|e| ApiError::invalid(e.to_string()))?;
    let rep = s
        .catalog
        .get(&repo)
        .await?
        .gc(GcOptions {
            grace,
            dry_run: b.dry_run,
        })
        .await?;
    Ok(Json(json!({
        "dry_run": rep.dry_run, "roots": rep.roots, "commits": rep.commits, "live_data": rep.live_data,
        "data_deleted": rep.data_deleted, "data_bytes_deleted": rep.data_bytes_deleted,
        "data_kept_young": rep.data_kept_young, "tokens_deleted": rep.tokens_deleted,
        "records_deleted": rep.records_deleted, "leaves_scanned": rep.leaves_scanned, "rescans": rep.rescans,
        "commits_retired": rep.commits_retired,
    })))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FsckBody {
    /// `none` (presence and size only; default), `all` (re-hash every data
    /// object) or `sample` (re-hash a random `sample_rate` of them).
    verify_data: Option<String>,
    /// Fraction of data objects to re-hash with `sample` (0.0 to 1.0).
    sample_rate: Option<f64>,
}

/// `FsckReport` as JSON (shared with the CLI's output).
pub(crate) fn fsck_json(rep: &FsckReport) -> Value {
    let problems: Vec<Value> = rep
        .problems
        .iter()
        .map(|p| json!({"kind": p.kind.as_str(), "key": p.key, "detail": p.detail}))
        .collect();
    json!({
        "refs": rep.refs, "commits": rep.commits, "nodes": rep.nodes,
        "staged_records": rep.staged_records, "data_objects": rep.data_objects,
        "data_verified": rep.data_verified, "rescanned": rep.rescanned, "problems": problems,
    })
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/fsck",
    tag = "maintenance",
    operation_id = "fsck",
    summary = "Check the repository's integrity (`admin`); read-only. Sets `ledge_fsck_problems{repo}`",
    params(("repo" = String, Path, description = "Repository name")),
    request_body = FsckBody,
    responses((status = 200, description = "Report (problems is empty when all is well)", body = crate::openapi::FsckReport))
)]
pub(crate) async fn fsck(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Json(b): Json<FsckBody>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Admin).await?;
    let verify_data = match (b.verify_data.as_deref().unwrap_or("none"), b.sample_rate) {
        ("none", None) => DataCheck::None,
        ("all", None) => DataCheck::All,
        ("sample", Some(rate)) if (0.0..=1.0).contains(&rate) => DataCheck::Sample(rate),
        ("sample", _) => {
            return Err(ApiError::invalid(
                "verify_data=sample needs sample_rate between 0 and 1",
            ));
        }
        (other, _) => {
            return Err(ApiError::invalid(format!(
                "verify_data {other:?} (none, all or sample; sample_rate only with sample)"
            )));
        }
    };
    let rep = s
        .catalog
        .get(&repo)
        .await?
        .fsck(&FsckOptions { verify_data })
        .await?;
    #[allow(clippy::cast_precision_loss)] // a gauge
    metrics::gauge!("ledge_fsck_problems", "repo" => repo.clone()).set(rep.problems.len() as f64);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    metrics::gauge!("ledge_fsck_last_run_timestamp_seconds", "repo" => repo.clone()).set(now);
    if !rep.is_clean() {
        tracing::warn!(repo, problems = rep.problems.len(), "fsck found problems");
    }
    Ok(Json(fsck_json(&rep)))
}

/// Fallback for requests that reach no route.
pub async fn not_found(req: Request) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not-found",
        format!("no route for {} {}", req.method(), req.uri().path()),
    )
}
