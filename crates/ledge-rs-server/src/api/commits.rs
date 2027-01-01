//! Operations that create commits: commit, merge, reset and revert.

use super::{
    ApiError, ApiResult, AppState, Arc, BTreeMap, Deserialize, Entry, Extension, Json,
    MergeOptions, MergeStrategy, Path, Principal, ResetScope, Response, State, StatusCode,
    ToSchema, Value, commit_json, created, json, need_on_branch, repo_as,
};
use crate::compaction::AutoCompactor;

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
    Extension(compactor): Extension<Arc<AutoCompactor>>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<CommitBody>,
) -> ApiResult<Response> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let r = repo_as(&s, &repo, &p, b.author).await?;
    let id = if let Some(changes) = b.changes {
        r.commit_changes(&branch, changes, &b.message, b.metadata)
            .await?
    } else {
        let id = r.commit(&branch, &b.message, b.metadata).await?;
        compactor.reset_count(&repo, &branch);
        id
    };
    Ok(created(commit_json(id, &r.commit_info(id).await?)))
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches/{branch}/compact",
    tag = "branches",
    operation_id = "compact",
    summary = "Fold sealed staging tokens into sorted segments (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    responses((status = 204, description = "Compacted"))
)]
pub(crate) async fn compact(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(compactor): Extension<Arc<AutoCompactor>>,
    Path((repo, branch)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    repo_as(&s, &repo, &p, None).await?.compact(&branch).await?;
    compactor.reset_count(&repo, &branch);
    Ok(StatusCode::NO_CONTENT)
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
    Extension(compactor): Extension<Arc<AutoCompactor>>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<ResetBody>,
) -> ApiResult<Json<Value>> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let r = repo_as(&s, &repo, &p, None).await?;
    match (b.hard, b.prefix, b.path) {
        (Some(to), None, None) => {
            let c = r.reset_hard(&branch, &to).await?;
            compactor.reset_count(&repo, &branch);
            Ok(Json(json!({"commit": c.to_string()})))
        }
        (None, prefix, path) => {
            let is_all = prefix.is_none() && path.is_none();
            let scope = match (prefix, path) {
                (None, None) => ResetScope::All,
                (Some(p), None) => ResetScope::Prefix(p),
                (None, Some(p)) => ResetScope::Path(p),
                (Some(_), Some(_)) => {
                    return Err(ApiError::invalid("pass at most one of path, prefix"));
                }
            };
            r.reset(&branch, scope).await?;
            if is_all {
                compactor.reset_count(&repo, &branch);
            }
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
