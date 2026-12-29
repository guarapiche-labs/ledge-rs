//! Branches and tags.

use super::{
    ApiResult, AppState, Arc, Deserialize, Extension, Json, Path, Principal, Response, Role, State,
    StatusCode, ToSchema, Value, created, json, need, need_on_branch, repo_as,
};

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

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/deleted-branches",
    tag = "branches",
    operation_id = "deleted_branches",
    summary = "Commits left behind by deleted branches and tags and by hard resets, still recoverable, newest first (`reader`)",
    params(("repo" = String, Path, description = "Repository name")),
    responses((status = 200, description = "What can be recovered: create a branch from its commit", body = Vec<crate::openapi::DeletedBranch>))
)]
pub(crate) async fn deleted_branches(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let deleted = s.catalog.get(&repo).await?.deleted_branches().await?;
    Ok(Json(json!(deleted)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/repos/{repo}/deleted-branches/{id}",
    tag = "branches",
    operation_id = "purge_deleted",
    summary = "Stop keeping a deleted branch's commit before its recovery window ends (`maintainer`)",
    params(("repo" = String, Path, description = "Repository name"), ("id" = String, Path, description = "Its `id` in the list")),
    responses((status = 204, description = "Purged: the next garbage collection may delete its data"))
)]
pub(crate) async fn purge_deleted(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    need(&s, &p, &repo, Role::Maintainer).await?;
    repo_as(&s, &repo, &p, None)
        .await?
        .purge_deleted(&id)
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
