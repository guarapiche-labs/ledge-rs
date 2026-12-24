//! Role bindings (ADR 0008): listing, granting and revoking roles (global
//! admins).

use super::{
    ApiError, ApiResult, AppState, Arc, AuthMode, Binding, Deserialize, Extension, Json, Path,
    Principal, Response, Role, State, StatusCode, Subject, ToSchema, created, json,
    require_global_admin,
};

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
