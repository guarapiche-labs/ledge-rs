//! Service principals and their access keys (admin only).

use super::{
    ApiError, ApiResult, AppState, Arc, AuthMode, Deserialize, Extension, Json, Path, Principal,
    Response, State, StatusCode, ToSchema, Value, created, json, require_global_admin,
};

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

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreatePrincipal {
    name: String,
    #[serde(default)]
    admin: bool,
}

#[utoipa::path(
    get,
    path = "/api/v1/principals",
    tag = "principals",
    operation_id = "list_principals",
    summary = "List service principals (global admins)",
    responses((status = 200, description = "Principals (secrets are never listed)", body = Vec<crate::openapi::PrincipalInfo>))
)]
pub(crate) async fn list_principals(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> ApiResult<Json<Value>> {
    require_global_admin(&s, &p).await?;
    let all = authenticator(&s)?.principals.list().await?;
    Ok(Json(json!(
        all.iter().map(principal_json).collect::<Vec<_>>()
    )))
}

#[utoipa::path(
    get,
    path = "/api/v1/principals/{name}",
    tag = "principals",
    operation_id = "get_principal",
    summary = "One service principal (global admins)",
    params(("name" = String, Path, description = "Principal name")),
    responses((status = 200, description = "The principal", body = crate::openapi::PrincipalInfo))
)]
pub(crate) async fn get_principal(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    require_global_admin(&s, &p).await?;
    Ok(Json(principal_json(
        &authenticator(&s)?.principals.get(&name).await?,
    )))
}

#[utoipa::path(
    post,
    path = "/api/v1/principals",
    tag = "principals",
    operation_id = "create_principal",
    summary = "Create a service principal (global admins)",
    request_body = CreatePrincipal,
    responses((status = 201, description = "Created", body = crate::openapi::PrincipalInfo))
)]
pub(crate) async fn create_principal(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Json(b): Json<CreatePrincipal>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let sp = authenticator(&s)?
        .principals
        .create(&b.name, b.admin)
        .await?;
    tracing::info!(by = %p.name, principal = %sp.name, admin = sp.admin, "principal created");
    let body = principal_json(&sp);
    Ok(crate::audit::with_admin_notice(
        created(body),
        sp.name,
        Some(json!({"admin": sp.admin})),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v1/principals/{name}",
    tag = "principals",
    operation_id = "delete_principal",
    summary = "Delete a service principal and its keys (global admins)",
    params(("name" = String, Path, description = "Principal name")),
    responses((status = 204, description = "Deleted"))
)]
pub(crate) async fn delete_principal(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let a = authenticator(&s)?;
    let ids = a.principals.delete(&name).await?;
    a.forget_keys(&ids);
    tracing::info!(by = %p.name, principal = %name, "principal deleted");
    Ok(crate::audit::with_admin_notice(
        StatusCode::NO_CONTENT,
        name,
        Some(json!({"revoked_keys": ids.len()})),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v1/principals/{name}/keys",
    tag = "principals",
    operation_id = "create_key",
    summary = "Create an access key; the secret is returned once (global admins)",
    params(("name" = String, Path, description = "Principal name")),
    responses((status = 201, description = "The new key", body = crate::openapi::NewKey))
)]
pub(crate) async fn create_key(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let k = authenticator(&s)?.principals.create_key(&name).await?;
    tracing::info!(by = %p.name, principal = %name, key = %k.access_key_id, "access key created");
    let key_id = k.access_key_id.clone();
    Ok(crate::audit::with_admin_notice(
        created(json!({"access_key_id": k.access_key_id, "secret": k.secret})),
        name,
        Some(json!({"access_key_id": key_id})),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v1/principals/{name}/keys/{id}",
    tag = "principals",
    operation_id = "delete_key",
    summary = "Revoke an access key (global admins)",
    params(("name" = String, Path, description = "Principal name"), ("id" = String, Path, description = "Access key id")),
    responses((status = 204, description = "Revoked"))
)]
pub(crate) async fn delete_key(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((name, id)): Path<(String, String)>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let a = authenticator(&s)?;
    a.principals.delete_key(&name, &id).await?;
    a.forget_keys(std::slice::from_ref(&id));
    tracing::info!(by = %p.name, principal = %name, key = %id, "access key revoked");
    Ok(crate::audit::with_admin_notice(
        StatusCode::NO_CONTENT,
        name,
        Some(json!({"access_key_id": id})),
    ))
}
