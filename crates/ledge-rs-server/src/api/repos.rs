//! Repositories: create, list, inspect and delete, and their settings (branch
//! protection, the recovery window).

use super::{
    ApiError, ApiResult, AppState, Arc, Deserialize, Extension, Json, Path, Principal, Repository,
    Response, Role, State, StatusCode, ToSchema, Value, created, json, need, role_in,
};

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
    /// Protected-branch patterns. Left out: unchanged.
    protected_branches: Option<Vec<String>>,
    /// Days a deleted branch or tag stays recoverable (0: not at all; at most
    /// 3650). Left out: unchanged.
    recovery_window_days: Option<u32>,
}

async fn settings_json(r: &Repository) -> ApiResult<Value> {
    Ok(json!({
        "protected_branches": r.protected_branches().await?,
        "recovery_window_days": r.recovery_window().await?,
    }))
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
    Ok(Json(settings_json(&r).await?))
}

#[utoipa::path(
    put,
    path = "/api/v1/repos/{repo}/settings",
    tag = "repositories",
    operation_id = "put_settings",
    summary = "Change repository settings (`admin`)",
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
    if b.protected_branches.is_none() && b.recovery_window_days.is_none() {
        return Err(ApiError::invalid(
            "settings: give protected_branches, recovery_window_days or both",
        ));
    }
    r.change_settings(b.protected_branches, b.recovery_window_days)
        .await?;
    let settings = settings_json(&r).await?;
    Ok(crate::audit::with_admin_notice(
        Json(settings.clone()),
        repo,
        Some(settings),
    ))
}
