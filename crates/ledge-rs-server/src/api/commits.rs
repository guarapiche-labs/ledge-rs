//! Operations that create commits: commit, merge, reset and revert.

use super::{
    ApiError, ApiResult, AppState, Arc, BTreeMap, CommitId, Deserialize, Entry, Extension,
    HeaderName, HeaderValue, Json, MergeOptions, MergeStrategy, Path, Principal, ResetScope,
    Response, State, ToSchema, Value, commit_json, created, json, need_on_branch, repo_as,
};
use ledge_rs_core::ExpectedHead;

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
    /// With `changes`: the commit id the changes are based on, or `"any"` for
    /// no check (design 0017). If the branch moved since, the commit fails
    /// with `409 head-moved`. Required with `changes`; requests without it are
    /// accepted as `"any"` until 0.3.0, with a `Deprecation` header.
    expected_head: Option<String>,
    /// With `expected_head`: `"paths"` (the default) fails only if one of the
    /// commit's own paths changed since that commit; `"exact"` fails if the
    /// branch moved at all.
    check: Option<String>,
}

/// When requests without `expected_head` were deprecated (2026-12-24, RFC 9745).
const EXPECTED_HEAD_DEPRECATED: &str = "@1798070400";

/// The body's expected head (design 0017): `None` if it names none (the
/// compatibility window until 0.3.0).
fn expected_head(b: &CommitBody) -> ApiResult<Option<ExpectedHead>> {
    if b.changes.is_none() {
        if b.expected_head.is_some() || b.check.is_some() {
            return Err(ApiError::invalid(
                "expected_head and check apply to commits with `changes` only",
            ));
        }
        return Ok(None);
    }
    let Some(head) = b.expected_head.as_deref() else {
        if b.check.is_some() {
            return Err(ApiError::invalid("check needs expected_head"));
        }
        return Ok(None);
    };
    if head == "any" {
        if b.check.is_some() {
            return Err(ApiError::invalid(
                "check needs a commit id in expected_head, not \"any\"",
            ));
        }
        return Ok(Some(ExpectedHead::Any));
    }
    let id: CommitId = head.parse().map_err(|_| {
        ApiError::invalid(format!(
            "expected_head: not a commit id or \"any\": {head:?}"
        ))
    })?;
    match b.check.as_deref() {
        None | Some("paths") => Ok(Some(ExpectedHead::Paths(id))),
        Some("exact") => Ok(Some(ExpectedHead::Exact(id))),
        Some(other) => Err(ApiError::invalid(format!(
            "check: {other:?} (expected \"paths\" or \"exact\")"
        ))),
    }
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
    let expected = expected_head(&b)?;
    let r = repo_as(&s, &repo, &p, b.author).await?;
    let (id, deprecated) = match b.changes {
        Some(changes) => {
            if expected.is_none() {
                tracing::warn!(
                    %repo, %branch,
                    "commit with `changes` but no `expected_head`: committed with no check; \
                     the field is required from 0.3.0 (design 0017)"
                );
            }
            let id = r
                .commit_changes(
                    &branch,
                    changes,
                    expected.unwrap_or(ExpectedHead::Any),
                    &b.message,
                    b.metadata,
                )
                .await?;
            (id, expected.is_none())
        }
        None => (r.commit(&branch, &b.message, b.metadata).await?, false),
    };
    let mut resp = created(commit_json(id, &r.commit_info(id).await?));
    if deprecated {
        resp.headers_mut().insert(
            HeaderName::from_static("deprecation"),
            HeaderValue::from_static(EXPECTED_HEAD_DEPRECATED),
        );
    }
    Ok(resp)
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
