//! History and inspection: resolving refs, commits, the log, listings,
//! signature checks, uncommitted changes and diffs.

use super::{
    ApiError, ApiResult, AppState, Arc, Deserialize, Error, Extension, IntoParams, Json, Path,
    Principal, Query, Role, State, Value, change_json, commit_json, json, need,
};
use axum::response::{IntoResponse, Response};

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
    let page = r
        .list_page(&reference, &q.prefix, q.after.as_deref(), limit)
        .await?;
    let entries: Vec<Value> = page
        .items
        .into_iter()
        .map(|(p, e)| json!({"path": p, "entry": e}))
        .collect();
    Ok(Json(
        json!({"entries": entries, "prefixes": Vec::<String>::new(), "next": page.next}),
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

/// A page of changes. Without either, every change comes at once, as a plain
/// array; that is deprecated.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct CompareQuery {
    /// Changes per page (default 1000, at most 10000).
    limit: Option<usize>,
    /// The `next` of the page before.
    after: Option<String>,
}

/// When answering with every change at once was deprecated (2026-12-26, RFC 9745).
const UNPAGED_DEPRECATED: &str = "@1798243200";

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/compare/{spec}",
    tag = "history",
    operation_id = "compare",
    summary = "Committed differences between two refs, paginated with `limit` or `after` (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("spec" = String, Path, description = "`<base>...<head>`: two ref expressions"), CompareQuery),
    responses((status = 200, description = "A page of changes, sorted by path. Without `limit` and `after`: every change, as an array, with a `Deprecation` header", body = crate::openapi::Comparison))
)]
pub(crate) async fn compare(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, spec)): Path<(String, String)>,
    Query(q): Query<CompareQuery>,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Reader).await?;
    let (base, head) = split_spec(&spec)?;
    let r = s.catalog.get(&repo).await?;
    let changes = |c: &[ledge_rs_core::Change]| c.iter().map(change_json).collect::<Vec<_>>();
    if q.limit.is_none() && q.after.is_none() {
        let all = r.diff(base, head).await?;
        let header = [("deprecation", UNPAGED_DEPRECATED)];
        return Ok((header, Json(json!(changes(&all)))).into_response());
    }
    // Resolved once and returned, so the next pages can name the same commits.
    let base = r.resolve(base).await?.to_string();
    let head = r.resolve(head).await?.to_string();
    let limit = q.limit.unwrap_or(1000).clamp(1, 10_000);
    let page = r.diff_page(&base, &head, q.after.as_deref(), limit).await?;
    Ok(Json(json!({
        "changes": changes(&page.items), "next": page.next, "base": base, "head": head,
    }))
    .into_response())
}

/// Commits counted per side by `compare/{spec}/counts`, by default and at most.
const COUNTS_DEFAULT: usize = 1000;
const COUNTS_MAX: usize = 10_000;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct CountsQuery {
    /// Where each count stops (default 1000, at most 10000). The merge base
    /// is found whatever the limit.
    limit: Option<usize>,
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/compare/{spec}/counts",
    tag = "history",
    operation_id = "compare_counts",
    summary = "How many commits each ref has that the other doesn't, and their merge base (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("spec" = String, Path, description = "`<left>...<right>`: two ref expressions"), CountsQuery),
    responses((status = 200, description = "Commits only on the left (`ahead`) and only on the right (`behind`), as `git rev-list --left-right --count` counts them", body = crate::openapi::CompareCounts))
)]
pub(crate) async fn compare_counts(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, spec)): Path<(String, String)>,
    Query(q): Query<CountsQuery>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let (left, right) = split_spec(&spec)?;
    let limit = q.limit.unwrap_or(COUNTS_DEFAULT).min(COUNTS_MAX);
    let c = s
        .catalog
        .get(&repo)
        .await?
        .ahead_behind(left, right, limit)
        .await?;
    Ok(Json(json!({
        "ahead": c.ahead,
        "behind": c.behind,
        "capped": c.capped,
        "merge_base": c.merge_base.map(|id| id.to_string()),
    })))
}

fn split_spec(spec: &str) -> ApiResult<(&str, &str)> {
    spec.split_once("...")
        .ok_or_else(|| ApiError::invalid("compare spec must be <base>...<head>"))
}
