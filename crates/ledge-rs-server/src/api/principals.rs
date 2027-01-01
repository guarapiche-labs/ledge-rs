//! Service principals and their access keys (admin only).

use std::collections::HashMap;

use axum::extract::Query;
use utoipa::IntoParams;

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

fn key_json(k: &crate::principals::AccessKey, usage: &HashMap<String, i64>) -> Value {
    json!({
        "id": k.id,
        "created_ms": k.created_ms,
        "expires_ms": k.expires_ms,
        "last_used_ms": usage.get(&k.id).copied(),
    })
}

fn principal_json(p: &crate::principals::ServicePrincipal, usage: &HashMap<String, i64>) -> Value {
    json!({
        "name": p.name,
        "admin": p.admin,
        "created_ms": p.created_ms,
        "keys": p.keys.iter().map(|k| key_json(k, usage)).collect::<Vec<_>>(),
    })
}

/// Parse a positive duration string (`90s`, `30m`, `24h`, `14d`) into milliseconds.
fn parse_duration_ms(spec: &str, what: &str) -> ApiResult<i64> {
    let s = spec.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: i64 = num
        .parse()
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| ApiError::invalid(format!("invalid {what} duration {spec:?}")))?;
    let unit_ms: i64 = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => {
            return Err(ApiError::invalid(format!(
                "invalid {what} duration {spec:?}; use a positive integer with s, m, h or d"
            )));
        }
    };
    n.checked_mul(unit_ms)
        .ok_or_else(|| ApiError::invalid(format!("{what} duration {spec:?} overflows")))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreatePrincipal {
    name: String,
    #[serde(default)]
    admin: bool,
}

#[derive(Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateKey {
    /// Optional absolute expiry time, Unix ms (mutually exclusive with `expires_in_seconds`).
    #[serde(default)]
    expires_ms: Option<i64>,
    /// Optional relative lifetime in seconds (mutually exclusive with `expires_ms`).
    #[serde(default)]
    #[schema(minimum = 1)]
    expires_in_seconds: Option<u64>,
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListKeysQuery {
    /// Only keys unused for at least this duration (`24h`, `30d`, `90d`).
    /// Never-used keys are measured from their creation time.
    unused_for: Option<String>,
    /// Only unexpired keys expiring within this duration (`14d`, `24h`).
    expiring_within: Option<String>,
    /// If `true`, only already-expired keys; if `false`, only unexpired keys.
    expired: Option<bool>,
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
    let principals = &authenticator(&s)?.principals;
    let all = principals.list().await?;
    let usage = principals.last_used_map().await?;
    Ok(Json(json!(
        all.iter()
            .map(|sp| principal_json(sp, &usage))
            .collect::<Vec<_>>()
    )))
}

#[utoipa::path(
    get,
    path = "/api/v1/keys",
    tag = "principals",
    operation_id = "list_keys",
    summary = "List access keys across service principals, with stale/expiry filters (global admins)",
    params(ListKeysQuery),
    responses((status = 200, description = "Access keys (secrets are never listed)", body = Vec<crate::openapi::PrincipalKeyInfo>))
)]
pub(crate) async fn list_keys(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Query(q): Query<ListKeysQuery>,
) -> ApiResult<Json<Value>> {
    require_global_admin(&s, &p).await?;
    let unused_ms = q
        .unused_for
        .as_deref()
        .map(|spec| parse_duration_ms(spec, "unused_for"))
        .transpose()?;
    let expiring_ms = q
        .expiring_within
        .as_deref()
        .map(|spec| parse_duration_ms(spec, "expiring_within"))
        .transpose()?;
    let principals = &authenticator(&s)?.principals;
    let all = principals.list().await?;
    let usage = principals.last_used_map().await?;
    let now = crate::principals::now_ms();
    let mut keys: Vec<(String, String, Value)> = Vec::new();
    for sp in all {
        for k in sp.keys {
            let last_used_ms = usage.get(&k.id).copied();
            if let Some(window) = unused_ms {
                let last_activity = last_used_ms.unwrap_or(k.created_ms);
                if last_activity > now.saturating_sub(window) {
                    continue;
                }
            }
            if let Some(window) = expiring_ms
                && !k.expires_within(now, window)
            {
                continue;
            }
            if let Some(want_expired) = q.expired
                && k.is_expired_at(now) != want_expired
            {
                continue;
            }
            let item = json!({
                "principal": sp.name,
                "id": k.id,
                "created_ms": k.created_ms,
                "expires_ms": k.expires_ms,
                "last_used_ms": last_used_ms,
            });
            keys.push((sp.name.clone(), k.id, item));
        }
    }
    keys.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(Json(json!(
        keys.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>()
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
    let principals = &authenticator(&s)?.principals;
    let sp = principals.get(&name).await?;
    let mut usage = HashMap::with_capacity(sp.keys.len());
    for k in &sp.keys {
        if let Some(ms) = principals.last_used(&k.id).await? {
            usage.insert(k.id.clone(), ms);
        }
    }
    Ok(Json(principal_json(&sp, &usage)))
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
    let body = principal_json(&sp, &HashMap::new());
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
    request_body(content = Option<CreateKey>, description = "Optional expiry settings; omit for a non-expiring key"),
    responses((status = 201, description = "The new key", body = crate::openapi::NewKey))
)]
pub(crate) async fn create_key(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
    body: Option<Json<Option<CreateKey>>>,
) -> ApiResult<Response> {
    require_global_admin(&s, &p).await?;
    let b = body.and_then(|Json(v)| v).unwrap_or_default();
    let expires_ms = match (b.expires_ms, b.expires_in_seconds) {
        (Some(_), Some(_)) => {
            return Err(ApiError::invalid(
                "set either expires_ms or expires_in_seconds, not both",
            ));
        }
        (Some(ms), None) => {
            if ms <= crate::principals::now_ms() {
                return Err(ApiError::invalid("expires_ms must be in the future"));
            }
            Some(ms)
        }
        (None, Some(0)) => {
            return Err(ApiError::invalid("expires_in_seconds must be at least 1"));
        }
        (None, Some(secs)) => {
            let delta_ms = i64::try_from(secs)
                .ok()
                .and_then(|sec| sec.checked_mul(1_000))
                .ok_or_else(|| ApiError::invalid("expires_in_seconds overflows"))?;
            let exp = crate::principals::now_ms()
                .checked_add(delta_ms)
                .ok_or_else(|| ApiError::invalid("expires_in_seconds overflows"))?;
            Some(exp)
        }
        (None, None) => None,
    };
    let k = authenticator(&s)?
        .principals
        .create_key_expiring(&name, expires_ms)
        .await?;
    tracing::info!(
        by = %p.name,
        principal = %name,
        key = %k.access_key_id,
        expires_ms = ?k.expires_ms,
        "access key created"
    );
    let key_id = k.access_key_id.clone();
    Ok(crate::audit::with_admin_notice(
        created(json!({
            "access_key_id": k.access_key_id,
            "secret": k.secret,
            "expires_ms": k.expires_ms,
        })),
        name,
        Some(json!({"access_key_id": key_id, "expires_ms": k.expires_ms})),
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
