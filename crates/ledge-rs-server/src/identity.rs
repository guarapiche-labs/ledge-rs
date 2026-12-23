//! Who is calling. Every `/api/v1` request is authenticated by middleware
//! that inserts a [`Principal`] into the request extensions.
//!
//! - `Authorization: Bearer <JWT>`: an OIDC identity ([`crate::oidc`]).
//! - `Authorization: Basic base64(access_key_id:secret)`: a service
//!   principal ([`crate::principals`]). Successful verifications are cached
//!   for 60 s (keyed by a hash of the secret), so Argon2 does not run on
//!   every request; revoking a key purges this pod's cache immediately and
//!   other pods' within 60 s.
//!
//! With [`Limits`] configured (design 0014), a client that has failed to
//! authenticate too often is refused before any credential is checked, and
//! each principal is rate-limited.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine;

use crate::access::Access;
use crate::api::AppState;
use crate::error::ApiError;
use crate::limits::Limits;
use crate::oidc::Oidc;
use crate::principals::PrincipalStore;

const KEY_CACHE_TTL: Duration = Duration::from_secs(60);

/// (access key id, BLAKE3 of secret) -> (verified at, principal).
type KeyCache = HashMap<(String, [u8; 32]), (Instant, Principal)>;

/// An authenticated caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    /// Recorded as committer.
    pub name: String,
    /// May manage principals and repository settings.
    pub admin: bool,
    /// `oidc`, `service` or `anonymous`.
    pub kind: &'static str,
    /// OIDC groups, from the configured groups claim (empty for service principals).
    pub groups: Vec<String>,
    /// The request this principal made (`x-request-id`), for audit events.
    pub request_id: Option<String>,
}

impl Principal {
    /// The caller when authentication is disabled.
    #[must_use]
    pub fn anonymous() -> Self {
        Self {
            name: "anonymous".into(),
            admin: true,
            kind: "anonymous",
            groups: Vec::new(),
            request_id: None,
        }
    }
}

/// Validates credentials.
#[derive(Debug)]
pub struct Authenticator {
    /// Service principals and their keys.
    pub principals: PrincipalStore,
    /// OIDC validation, if issuers are configured.
    pub oidc: Option<Oidc>,
    /// OIDC principal names that are admins.
    pub admins: HashSet<String>,
    /// Role bindings (ADR 0008).
    pub access: Access,
    cache: Mutex<KeyCache>,
    limits: Option<Arc<Limits>>,
}

impl Authenticator {
    /// An authenticator.
    #[must_use]
    pub fn new(principals: PrincipalStore, oidc: Option<Oidc>, admins: HashSet<String>) -> Self {
        Self {
            access: Access::new(principals.namespace()).with_integrity(principals.integrity()),
            principals,
            oidc,
            admins,
            cache: Mutex::default(),
            limits: None,
        }
    }

    /// Enforce request limits (design 0014). Without this, there are none.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = Some(Arc::new(limits));
        self
    }

    /// The request limits, if any.
    #[must_use]
    pub fn limits(&self) -> Option<&Limits> {
        self.limits.as_deref()
    }

    /// [`Authenticator::authenticate`] for a request from client `ip`, under
    /// the limits: failures are counted per address (per /64 for IPv6), and
    /// the principal is rate-limited. A client with too many recent failures
    /// gets only the cheap checks (#283): an access key verified in the last
    /// minute, or a token signed by a key already fetched. Anything that
    /// would need Argon2, a storage read or a request to the issuer is refused
    /// with `429`. So bogus credentials can't make the server work, and one
    /// failing client doesn't lock out every client behind the same address.
    pub async fn authenticate_from(
        &self,
        authorization: Option<&str>,
        ip: &str,
    ) -> Result<Principal, ApiError> {
        let Some(limits) = self.limits() else {
            return self.authenticate(authorization).await;
        };
        // Requests without credentials are cheap (no lookup), so they are
        // neither refused nor counted here.
        if authorization.is_none() {
            return self.authenticate(authorization).await;
        }
        let wait = limits.failure_wait(ip);
        let p = match self.authenticate_with(authorization, wait.is_some()).await {
            Ok(Some(p)) => p,
            Ok(None) => {
                let wait = wait.unwrap_or_default();
                return Err(limits.refuse_failures(ip, wait));
            }
            Err(e) => {
                if e.status == StatusCode::UNAUTHORIZED {
                    limits.record_failure(ip);
                }
                return Err(e);
            }
        };
        limits.check_principal(&p.name)?;
        Ok(p)
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, KeyCache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Forget cached verifications of these keys (after revocation).
    pub fn forget_keys(&self, ids: &[String]) {
        self.cache().retain(|(id, _), _| !ids.contains(id));
    }

    /// Check access-key credentials. With `cheap`, only the cache is
    /// consulted: `Ok(None)` if the key would need verifying.
    async fn basic(&self, b64: &str, cheap: bool) -> Result<Option<Principal>, ApiError> {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|_| ApiError::unauthenticated("malformed basic credentials"))?;
        let raw = String::from_utf8(raw)
            .map_err(|_| ApiError::unauthenticated("malformed basic credentials"))?;
        let (id, secret) = raw
            .split_once(':')
            .ok_or_else(|| ApiError::unauthenticated("malformed basic credentials"))?;
        let digest = *blake3::hash(secret.as_bytes()).as_bytes();
        let cache_key = (id.to_owned(), digest);
        if let Some((at, p)) = self.cache().get(&cache_key).cloned()
            && at.elapsed() < KEY_CACHE_TTL
        {
            return Ok(Some(p));
        }
        if cheap {
            return Ok(None);
        }
        let sp = self
            .principals
            .verify(id, secret)
            .await?
            .ok_or_else(|| ApiError::unauthenticated("invalid access key"))?;
        let p = Principal {
            name: sp.name,
            admin: sp.admin,
            kind: "service",
            groups: Vec::new(),
            request_id: None,
        };
        let mut cache = self.cache();
        if cache.len() > 10_000 {
            cache.clear();
        }
        cache.insert(cache_key, (Instant::now(), p.clone()));
        Ok(Some(p))
    }

    /// Check a bearer token. With `cheap`, only keys already fetched are
    /// used: `Ok(None)` if the token's key would need fetching.
    async fn bearer(&self, token: &str, cheap: bool) -> Result<Option<Principal>, ApiError> {
        let oidc = self.oidc.as_ref().ok_or_else(|| {
            ApiError::unauthenticated("bearer tokens are not enabled (no OIDC issuer configured)")
        })?;
        let id = if cheap {
            oidc.validate_cached(token).await
        } else {
            oidc.validate(token).await.map(Some)
        };
        let Some(id) = id.map_err(ApiError::unauthenticated)? else {
            return Ok(None);
        };
        Ok(Some(Principal {
            admin: self.admins.contains(&id.name),
            name: id.name,
            kind: "oidc",
            groups: id.groups,
            request_id: None,
        }))
    }

    /// Authenticate an `Authorization` header value.
    pub async fn authenticate(&self, authorization: Option<&str>) -> Result<Principal, ApiError> {
        self.authenticate_with(authorization, false)
            .await?
            .ok_or_else(|| ApiError::unauthenticated("credentials could not be checked"))
    }

    /// Authenticate, with only the cheap checks if `cheap` (see
    /// [`Authenticator::authenticate_from`]): `Ok(None)` if the credentials
    /// would need expensive work.
    async fn authenticate_with(
        &self,
        authorization: Option<&str>,
        cheap: bool,
    ) -> Result<Option<Principal>, ApiError> {
        let value = authorization
            .ok_or_else(|| ApiError::unauthenticated("missing Authorization header"))?;
        if let Some(t) = value.strip_prefix("Bearer ") {
            self.bearer(t.trim(), cheap).await
        } else if let Some(b) = value.strip_prefix("Basic ") {
            self.basic(b, cheap).await
        } else {
            Err(ApiError::unauthenticated(
                "unsupported Authorization scheme (use Bearer or Basic)",
            ))
        }
    }
}

/// How requests are authenticated.
#[derive(Clone, Debug)]
pub enum AuthMode {
    /// No authentication (local development only; logged loudly at startup).
    None,
    /// OIDC bearer tokens and/or service-principal access keys.
    Enforced(Arc<Authenticator>),
}

/// Middleware: authenticate the request and attach its [`Principal`].
pub async fn authenticate(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let principal = match &state.auth {
        AuthMode::None => Principal::anonymous(),
        AuthMode::Enforced(a) => {
            let h = req
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            let ip = match a.limits() {
                Some(l) => client_ip(l, &req),
                None => String::new(),
            };
            a.authenticate_from(h, &ip).await?
        }
    };
    tracing::Span::current().record("principal", principal.name.as_str());
    let mut principal = principal;
    principal.request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    req.extensions_mut().insert(principal.clone());
    let mut resp = next.run(req).await;
    // for the audit middleware outside this one (design 0012)
    resp.extensions_mut().insert(principal);
    Ok(resp)
}

/// The client IP of `req` (see [`Limits::client_ip`]).
#[must_use]
pub fn client_ip(limits: &Limits, req: &Request) -> String {
    let peer = req
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip());
    let xff = req
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok());
    limits.client_ip(peer, xff)
}

/// Reject non-admins.
pub fn require_admin(p: &Principal) -> Result<(), ApiError> {
    if p.admin {
        Ok(())
    } else {
        Err(ApiError::forbidden(format!("{} is not an admin", p.name)))
    }
}
