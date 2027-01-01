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
    router_with_routing(state, audit, body, None)
}

/// Like [`router_with_limits`], routing merges to their branch's owner among
/// the replicas (design 0019, "Several replicas").
pub fn router_with_routing(
    state: Arc<AppState>,
    audit: Arc<crate::audit::Audit>,
    body: BodyLimits,
    routing: Option<Arc<crate::routing::Routing>>,
) -> Router {
    router_with_direct_reads(
        state,
        audit,
        body,
        routing,
        Arc::new(crate::direct_reads::DirectReads::default()),
    )
}

/// Like [`router_with_routing`], with explicit direct-read settings and
/// signer (design 0028, #42).
pub fn router_with_direct_reads(
    state: Arc<AppState>,
    audit: Arc<crate::audit::Audit>,
    body: BodyLimits,
    routing: Option<Arc<crate::routing::Routing>>,
    direct_reads: Arc<crate::direct_reads::DirectReads>,
) -> Router {
    router_with_compaction(
        state,
        audit,
        body,
        routing,
        direct_reads,
        Arc::new(crate::compaction::AutoCompactor::disabled()),
    )
}

/// Like [`router_with_direct_reads`], with automatic background staging
/// compaction (design 0026).
pub fn router_with_compaction(
    state: Arc<AppState>,
    audit: Arc<crate::audit::Audit>,
    body: BodyLimits,
    routing: Option<Arc<crate::routing::Routing>>,
    direct_reads: Arc<crate::direct_reads::DirectReads>,
    compactor: Arc<crate::compaction::AutoCompactor>,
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
        .route("/repos/{repo}/branches/{branch}/compact", post(compact))
        .route("/repos/{repo}/branches/{branch}/merge", post(merge))
        .route("/repos/{repo}/branches/{branch}/reset", post(reset))
        .route("/repos/{repo}/branches/{branch}/revert", post(revert))
        .route("/repos/{repo}/tags", get(list_tags).post(create_tag))
        .route("/repos/{repo}/tags/{tag}", delete(delete_tag))
        .route("/repos/{repo}/refs/{reference}", get(rev_parse))
        .route("/repos/{repo}/refs/{reference}/log", get(log))
        .route("/repos/{repo}/refs/{reference}/tree", get(tree))
        .route("/repos/{repo}/refs/{reference}/verify", get(verify))
        .route("/repos/{repo}/refs/{reference}/locations", post(locations))
        .route(
            "/repos/{repo}/refs/{reference}/objects/{*path}",
            get(get_object),
        )
        .route("/repos/{repo}/refs/{reference}/stat/{*path}", get(stat))
        .route("/repos/{repo}/commits/{id}", get(show_commit))
        .route("/repos/{repo}/compare/{spec}", get(compare))
        .route("/repos/{repo}/compare/{spec}/counts", get(compare_counts))
        .route("/repos/{repo}/uploads", post(upload))
        .route("/repos/{repo}/gc", post(gc))
        .route("/repos/{repo}/fsck", post(fsck))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate))
        // Public, like the probes: the API description (#19).
        .route("/openapi.json", get(openapi_json))
        .layer(DefaultBodyLimit::max(body.json))
        .layer(Extension(body))
        .layer(Extension(direct_reads))
        .layer(Extension(compactor))
        .layer(middleware::from_fn_with_state(body, problem_for_too_large));

    let mut app = Router::new()
        .nest("/api/v1", api)
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .fallback(not_found)
        .route_layer(middleware::from_fn(crate::observability::track))
        .route_layer(middleware::from_fn(crate::audit::requests))
        .layer(crate::audit::layer(audit));
    // Outside authentication and audit (the owner does both), inside the
    // request id (forwarded with the request).
    if let Some(r) = routing {
        app = app.layer(middleware::from_fn_with_state(r, crate::routing::route));
    }
    app.layer(PropagateRequestIdLayer::x_request_id())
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

pub(crate) mod bindings;
pub(crate) mod commits;
pub(crate) mod history;
pub(crate) mod maintenance;
pub(crate) mod objects;
pub(crate) mod principals;
pub(crate) mod probes;
pub(crate) mod refs;
pub(crate) mod repos;

// The handlers, for the router above.
use bindings::{grant_access, list_access, revoke_access};
use commits::{commit, compact, merge, reset, revert};
use history::{compare, compare_counts, log, rev_parse, show_commit, status, tree, verify};
use maintenance::{fsck, gc};
use objects::{
    copy, delete_object, delete_prefix, get_object, locations, move_paths, put_object, stat, upload,
};
use principals::{
    create_key, create_principal, delete_key, delete_principal, get_principal, list_principals,
};
use probes::{get_audit, readyz, signing_keys, whoami};
use refs::{
    create_branch, create_tag, delete_branch, delete_tag, get_branch, list_branches, list_tags,
};
use repos::{create_repo, delete_repo, get_repo, get_settings, list_repos, put_settings};

/// Fallback for requests that reach no route.
pub async fn not_found(req: Request) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not-found",
        format!("no route for {} {}", req.method(), req.uri().path()),
    )
}
