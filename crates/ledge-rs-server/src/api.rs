//! HTTP routes: git operations as REST resources (design note 0002).
//!
//! Handler convention: `s` = state, `p` = principal, `b` = request body.

#![allow(clippy::many_single_char_names)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Extension, Json, Router};
use futures::TryStreamExt;
use ledge_rs_core::{
    Change, CommitId, Entry, Error, GcOptions, MergeOptions, MergeStrategy, ObjectOptions,
    Repository, ResetScope,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;

use crate::catalog::Catalog;
use crate::error::{ApiError, ApiResult};
use crate::identity::{AuthMode, Principal, authenticate, require_admin};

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
    let api = Router::new()
        .route("/whoami", get(whoami))
        .route("/principals", get(list_principals).post(create_principal))
        .route(
            "/principals/{name}",
            get(get_principal).delete(delete_principal),
        )
        .route("/principals/{name}/keys", post(create_key))
        .route("/principals/{name}/keys/{id}", delete(delete_key))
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
        .route(
            "/repos/{repo}/refs/{reference}/objects/{*path}",
            get(get_object),
        )
        .route("/repos/{repo}/refs/{reference}/stat/{*path}", get(stat))
        .route("/repos/{repo}/commits/{id}", get(show_commit))
        .route("/repos/{repo}/compare/{spec}", get(compare))
        .route("/repos/{repo}/uploads", post(upload))
        .route("/repos/{repo}/gc", post(gc))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate));

    Router::new()
        .nest("/api/v1", api)
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .fallback(not_found)
        .route_layer(middleware::from_fn(crate::observability::track))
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
        .with_identity(p.name.clone(), author))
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

async fn whoami(Extension(p): Extension<Principal>) -> Json<Value> {
    Json(json!({"name": p.name, "admin": p.admin, "kind": p.kind}))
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreatePrincipal {
    name: String,
    #[serde(default)]
    admin: bool,
}

async fn list_principals(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> ApiResult<Json<Value>> {
    require_admin(&p)?;
    let all = authenticator(&s)?.principals.list().await?;
    Ok(Json(json!(
        all.iter().map(principal_json).collect::<Vec<_>>()
    )))
}

async fn get_principal(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    require_admin(&p)?;
    Ok(Json(principal_json(
        &authenticator(&s)?.principals.get(&name).await?,
    )))
}

async fn create_principal(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Json(b): Json<CreatePrincipal>,
) -> ApiResult<Response> {
    require_admin(&p)?;
    let sp = authenticator(&s)?
        .principals
        .create(&b.name, b.admin)
        .await?;
    tracing::info!(by = %p.name, principal = %sp.name, admin = sp.admin, "principal created");
    Ok(created(principal_json(&sp)))
}

async fn delete_principal(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    require_admin(&p)?;
    let a = authenticator(&s)?;
    let ids = a.principals.delete(&name).await?;
    a.forget_keys(&ids);
    tracing::info!(by = %p.name, principal = %name, "principal deleted");
    Ok(StatusCode::NO_CONTENT)
}

async fn create_key(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    require_admin(&p)?;
    let k = authenticator(&s)?.principals.create_key(&name).await?;
    tracing::info!(by = %p.name, principal = %name, key = %k.access_key_id, "access key created");
    Ok(created(
        json!({"access_key_id": k.access_key_id, "secret": k.secret}),
    ))
}

async fn delete_key(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((name, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    require_admin(&p)?;
    let a = authenticator(&s)?;
    a.principals.delete_key(&name, &id).await?;
    a.forget_keys(std::slice::from_ref(&id));
    tracing::info!(by = %p.name, principal = %name, key = %id, "access key revoked");
    Ok(StatusCode::NO_CONTENT)
}

// ---- repositories --------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRepo {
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

async fn list_repos(State(s): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.catalog.list().await?)))
}

async fn create_repo(
    State(s): State<Arc<AppState>>,
    Json(b): Json<CreateRepo>,
) -> ApiResult<Response> {
    let r = s.catalog.create(&b.name, &b.default_branch).await?;
    Ok(created(repo_info(&b.name, &r).await?))
}

async fn get_repo(
    State(s): State<Arc<AppState>>,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    let r = s.catalog.get(&repo).await?;
    Ok(Json(repo_info(&repo, &r).await?))
}

async fn delete_repo(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
) -> ApiResult<StatusCode> {
    require_admin(&p)?;
    s.catalog.delete(&repo).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    protected_branches: Vec<String>,
}

async fn get_settings(
    State(s): State<Arc<AppState>>,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    let r = s.catalog.get(&repo).await?;
    Ok(Json(
        json!({"protected_branches": r.protected_branches().await?}),
    ))
}

async fn put_settings(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Json(b): Json<Settings>,
) -> ApiResult<Json<Value>> {
    require_admin(&p)?;
    let r = s.catalog.get(&repo).await?;
    r.set_protected_branches(b.protected_branches).await?;
    Ok(Json(
        json!({"protected_branches": r.protected_branches().await?}),
    ))
}

// ---- branches and tags ----------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBranch {
    name: String,
    start: Option<String>,
}

async fn list_branches(
    State(s): State<Arc<AppState>>,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    let r = s.catalog.get(&repo).await?;
    let mut out = Vec::new();
    for name in r.branches().await? {
        if let Ok(st) = r.branch_state(&name).await {
            out.push(json!({"name": name, "commit": st.commit.to_string()}));
        }
    }
    Ok(Json(json!(out)))
}

async fn create_branch(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Json(b): Json<CreateBranch>,
) -> ApiResult<Response> {
    let r = repo_as(&s, &repo, &p, None).await?;
    let start = b.start.unwrap_or_else(|| r.config().default_branch.clone());
    let c = r.create_branch(&b.name, &start).await?;
    Ok(created(json!({"name": b.name, "commit": c.to_string()})))
}

async fn get_branch(
    State(s): State<Arc<AppState>>,
    Path((repo, branch)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let r = s.catalog.get(&repo).await?;
    let st = r.branch_state(&branch).await?;
    Ok(Json(json!({
        "name": branch,
        "commit": st.commit.to_string(),
        "protected": r.is_protected(&branch).await?,
    })))
}

async fn delete_branch(
    State(s): State<Arc<AppState>>,
    Path((repo, branch)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    s.catalog.get(&repo).await?.delete_branch(&branch).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTag {
    name: String,
    #[serde(rename = "ref")]
    reference: String,
}

async fn list_tags(
    State(s): State<Arc<AppState>>,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    let tags = s.catalog.get(&repo).await?.tags().await?;
    Ok(Json(json!(
        tags.into_iter()
            .map(|(n, c)| json!({"name": n, "commit": c.to_string()}))
            .collect::<Vec<_>>()
    )))
}

async fn create_tag(
    State(s): State<Arc<AppState>>,
    Path(repo): Path<String>,
    Json(b): Json<CreateTag>,
) -> ApiResult<Response> {
    let c = s
        .catalog
        .get(&repo)
        .await?
        .create_tag(&b.name, &b.reference)
        .await?;
    Ok(created(json!({"name": b.name, "commit": c.to_string()})))
}

async fn delete_tag(
    State(s): State<Arc<AppState>>,
    Path((repo, tag)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    s.catalog.get(&repo).await?.delete_tag(&tag).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- objects ---------------------------------------------------------------------

async fn put_object(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch, path)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let r = repo_as(&s, &repo, &p, None).await?;
    let e = r
        .put_stream(&branch, &path, body_stream(body), &object_options(&headers))
        .await?;
    Ok(created(json!({"path": path, "entry": e})))
}

async fn delete_object(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch, path)): Path<(String, String, String)>,
) -> ApiResult<StatusCode> {
    repo_as(&s, &repo, &p, None)
        .await?
        .delete(&branch, &path)
        .await?;
    Ok(StatusCode::NO_CONTENT)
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

async fn get_object(
    State(s): State<Arc<AppState>>,
    Path((repo, reference, path)): Path<(String, String, String)>,
) -> ApiResult<Response> {
    let r = s.catalog.get(&repo).await?;
    let (entry, stream) = r
        .read_stream(&reference, &path)
        .await?
        .ok_or_else(|| object_not_found(&reference, &path))?;
    Ok((entry_headers(&entry), Body::from_stream(stream)).into_response())
}

async fn stat(
    State(s): State<Arc<AppState>>,
    Path((repo, reference, path)): Path<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let e = s
        .catalog
        .get(&repo)
        .await?
        .stat(&reference, &path)
        .await?
        .ok_or_else(|| object_not_found(&reference, &path))?;
    Ok(Json(json!({"path": path, "entry": e})))
}

async fn upload(
    State(s): State<Arc<AppState>>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let r = s.catalog.get(&repo).await?;
    let e = r
        .upload_stream(body_stream(body), &object_options(&headers))
        .await?;
    Ok(created(json!({"entry": e})))
}

// ---- history and inspection ---------------------------------------------------------

#[derive(Deserialize)]
struct Page {
    limit: Option<usize>,
    after: Option<String>,
    #[serde(default)]
    prefix: String,
}

async fn rev_parse(
    State(s): State<Arc<AppState>>,
    Path((repo, reference)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let c = s.catalog.get(&repo).await?.resolve(&reference).await?;
    Ok(Json(json!({"ref": reference, "commit": c.to_string()})))
}

async fn show_commit(
    State(s): State<Arc<AppState>>,
    Path((repo, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let r = s.catalog.get(&repo).await?;
    let id = r.resolve(&id).await?;
    Ok(Json(commit_json(id, &r.commit_info(id).await?)))
}

async fn log(
    State(s): State<Arc<AppState>>,
    Path((repo, reference)): Path<(String, String)>,
    Query(q): Query<Page>,
) -> ApiResult<Json<Value>> {
    let r = s.catalog.get(&repo).await?;
    let limit = q.limit.unwrap_or(50).clamp(1, 1000);
    // Cursor: continue from the first parent of the last commit returned.
    let start = match &q.after {
        Some(after) => format!("{after}~1"),
        None => reference.clone(),
    };
    let commits = match r.log(&start, limit + 1).await {
        Ok(c) => c,
        Err(Error::NotFound(_)) if q.after.is_some() => Vec::new(), // past the root
        Err(e) => return Err(e.into()),
    };
    let more = commits.len() > limit;
    let page: Vec<Value> = commits
        .iter()
        .take(limit)
        .map(|(id, c)| commit_json(*id, c))
        .collect();
    let next = if more {
        commits.get(limit - 1).map(|(id, _)| id.to_string())
    } else {
        None
    };
    Ok(Json(json!({"commits": page, "next": next})))
}

async fn tree(
    State(s): State<Arc<AppState>>,
    Path((repo, reference)): Path<(String, String)>,
    Query(q): Query<Page>,
) -> ApiResult<Json<Value>> {
    let r = s.catalog.get(&repo).await?;
    let limit = q.limit.unwrap_or(1000).clamp(1, 10_000);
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
    Ok(Json(json!({"entries": entries, "next": next})))
}

async fn status(
    State(s): State<Arc<AppState>>,
    Path((repo, branch)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let changes = s.catalog.get(&repo).await?.uncommitted(&branch).await?;
    Ok(Json(json!(
        changes.iter().map(change_json).collect::<Vec<_>>()
    )))
}

async fn compare(
    State(s): State<Arc<AppState>>,
    Path((repo, spec)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let (base, head) = spec
        .split_once("...")
        .ok_or_else(|| ApiError::invalid("compare spec must be <base>...<head>"))?;
    let changes = s.catalog.get(&repo).await?.diff(base, head).await?;
    Ok(Json(json!(
        changes.iter().map(change_json).collect::<Vec<_>>()
    )))
}

// ---- operations that create commits -------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitBody {
    message: String,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    author: Option<String>,
    /// Present: commit these entries directly (`commit_changes`), bypassing staging.
    changes: Option<BTreeMap<String, Option<Entry>>>,
}

async fn commit(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<CommitBody>,
) -> ApiResult<Response> {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeBody {
    source: String,
    #[serde(default)]
    strategy: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    author: Option<String>,
}

async fn merge(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, dest)): Path<(String, String)>,
    Json(b): Json<MergeBody>,
) -> ApiResult<Response> {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetBody {
    path: Option<String>,
    prefix: Option<String>,
    /// Move the branch to this ref and discard uncommitted changes.
    hard: Option<String>,
}

async fn reset(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<ResetBody>,
) -> ApiResult<Json<Value>> {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevertBody {
    commit: String,
    parent: Option<usize>,
    author: Option<String>,
}

async fn revert(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<RevertBody>,
) -> ApiResult<Response> {
    let r = repo_as(&s, &repo, &p, b.author).await?;
    let id = r.revert(&branch, &b.commit, b.parent).await?;
    Ok(created(commit_json(id, &r.commit_info(id).await?)))
}

// ---- maintenance ---------------------------------------------------------------

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GcBody {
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

async fn gc(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Json(b): Json<GcBody>,
) -> ApiResult<Json<Value>> {
    require_admin(&p)?;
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
    })))
}

/// Fallback for requests that reach no route.
pub async fn not_found(req: Request) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not-found",
        format!("no route for {} {}", req.method(), req.uri().path()),
    )
}
