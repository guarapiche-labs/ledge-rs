//! Probes and identity: readiness, `whoami`, the signing keys, and the audit
//! log query.

use super::{
    ApiError, ApiResult, AppState, Arc, AuthMode, Deserialize, Extension, IntoParams, IntoResponse,
    Json, Principal, Query, Response, Role, State, StatusCode, Value, json, require_global_admin,
};

pub(super) async fn readyz(State(s): State<Arc<AppState>>) -> Response {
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
