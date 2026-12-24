//! Maintenance (admin only): garbage collection and integrity checks.

use super::{
    ApiError, ApiResult, AppState, Arc, DataCheck, Deserialize, Duration, Extension, FsckOptions,
    FsckReport, GcOptions, Json, Path, Principal, Role, Serialize, State, ToSchema, Value, json,
    need,
};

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
