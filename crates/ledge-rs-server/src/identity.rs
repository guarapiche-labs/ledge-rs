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
use crate::principals::{EXPIRY_WARN_WINDOW_MS, PrincipalStore, now_ms};

const KEY_CACHE_TTL: Duration = Duration::from_secs(60);
const LAST_USED_INTERVAL: Duration = Duration::from_hours(1);
const WARN_LOG_INTERVAL: Duration = Duration::from_hours(1);
const MAX_TRACKED_KEYS: usize = 10_000;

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
    /// Access key id for `service` principals (absent for OIDC/anonymous).
    pub key_id: Option<String>,
    /// Optional access key expiry, Unix ms (for `service` principals).
    pub key_expires_ms: Option<i64>,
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
            key_id: None,
            key_expires_ms: None,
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
    last_used_writes: Mutex<HashMap<String, Instant>>,
    expiry_warn_logs: Mutex<HashMap<String, Instant>>,
    last_used_interval: Duration,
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
            last_used_writes: Mutex::default(),
            expiry_warn_logs: Mutex::default(),
            last_used_interval: LAST_USED_INTERVAL,
            limits: None,
        }
    }

    /// Override the minimum interval between `last_used` storage writes per key per pod.
    #[must_use]
    pub fn with_last_used_interval(mut self, interval: Duration) -> Self {
        self.last_used_interval = interval;
        self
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
        self.last_used_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|id, _| !ids.contains(id));
        self.expiry_warn_logs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|id, _| !ids.contains(id));
    }

    fn claim_throttle(
        map: &Mutex<HashMap<String, Instant>>,
        key_id: &str,
        interval: Duration,
    ) -> bool {
        let mut guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let due = guard
            .get(key_id)
            .is_none_or(|last| last.elapsed() >= interval);
        if due {
            if guard.len() >= MAX_TRACKED_KEYS {
                guard.retain(|_, last| last.elapsed() < interval);
                if guard.len() >= MAX_TRACKED_KEYS {
                    guard.clear();
                }
            }
            guard.insert(key_id.to_owned(), Instant::now());
        }
        due
    }

    /// Persist `last_used` (throttled per key per pod) and warn when a key in
    /// use expires within 14 days (metric + throttled log).
    async fn note_key_use(&self, p: &Principal, key_id: &str, expires_ms: Option<i64>) {
        let now = now_ms();
        if Self::claim_throttle(&self.last_used_writes, key_id, self.last_used_interval)
            && let Err(e) = self.principals.record_last_used(key_id, now).await
        {
            tracing::warn!(
                principal = %p.name,
                key = key_id,
                "failed to record access key last_used: {e}"
            );
        }
        if let Some(exp) = expires_ms
            && now < exp
            && exp.saturating_sub(now) <= EXPIRY_WARN_WINDOW_MS
        {
            metrics::counter!(
                "ledge_auth_expiring_key_uses_total",
                "principal" => p.name.clone(),
                "key" => key_id.to_owned(),
            )
            .increment(1);
            if Self::claim_throttle(&self.expiry_warn_logs, key_id, WARN_LOG_INTERVAL) {
                let remaining_seconds = exp.saturating_sub(now) / 1_000;
                tracing::warn!(
                    principal = %p.name,
                    key = key_id,
                    expires_ms = exp,
                    remaining_seconds,
                    "service principal access key expires within 14 days"
                );
            }
        }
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
        let cached = self.cache().get(&cache_key).cloned();
        if let Some((at, p)) = cached
            && at.elapsed() < KEY_CACHE_TTL
        {
            if p.key_expires_ms.is_some_and(|exp| now_ms() >= exp) {
                self.cache().remove(&cache_key);
                tracing::debug!(
                    principal = %p.name,
                    key = id,
                    expires_ms = ?p.key_expires_ms,
                    "access key expired"
                );
                return Err(ApiError::unauthenticated("invalid access key"));
            }
            if !cheap {
                self.note_key_use(&p, id, p.key_expires_ms).await;
            }
            return Ok(Some(p));
        }
        if cheap {
            return Ok(None);
        }
        let verified = self
            .principals
            .verify_key(id, secret)
            .await?
            .ok_or_else(|| ApiError::unauthenticated("invalid access key"))?;
        let p = Principal {
            name: verified.principal.name,
            admin: verified.principal.admin,
            kind: "service",
            groups: Vec::new(),
            request_id: None,
            key_id: Some(verified.key_id.clone()),
            key_expires_ms: verified.expires_ms,
        };
        {
            let mut cache = self.cache();
            if cache.len() > MAX_TRACKED_KEYS {
                cache.clear();
            }
            cache.insert(cache_key, (Instant::now(), p.clone()));
        }
        self.note_key_use(&p, &verified.key_id, verified.expires_ms)
            .await;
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
            key_id: None,
            key_expires_ms: None,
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
    let xff = crate::audit::forwarded_for(req.headers());
    limits.client_ip(peer, xff.as_deref())
}

/// Reject non-admins.
pub fn require_admin(p: &Principal) -> Result<(), ApiError> {
    if p.admin {
        Ok(())
    } else {
        Err(ApiError::forbidden(format!("{} is not an admin", p.name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expiring_key_metric_counts_only_keys_within_14_days() {
        let store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let principals = PrincipalStore::new(store, "lake");
        principals.create("svc", false).await.unwrap();
        let permanent = principals.create_key("svc").await.unwrap();
        let far = principals
            .create_key_expiring("svc", Some(now_ms() + 30 * 86_400_000))
            .await
            .unwrap();
        let soon = principals
            .create_key_expiring("svc", Some(now_ms() + 3 * 86_400_000))
            .await
            .unwrap();

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let auth = Authenticator::new(principals, None, HashSet::new());
        let basic = |id: &str, secret: &str| {
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"))
            )
        };
        auth.authenticate(Some(&basic(&permanent.access_key_id, &permanent.secret)))
            .await
            .unwrap();
        auth.authenticate(Some(&basic(&far.access_key_id, &far.secret)))
            .await
            .unwrap();
        auth.authenticate(Some(&basic(&soon.access_key_id, &soon.secret)))
            .await
            .unwrap();
        // Second call hits KeyCache and still increments the counter.
        auth.authenticate(Some(&basic(&soon.access_key_id, &soon.secret)))
            .await
            .unwrap();

        let out = handle.render();
        let want = format!(
            "ledge_auth_expiring_key_uses_total{{principal=\"svc\",key=\"{}\"}} 2",
            soon.access_key_id
        );
        assert!(out.contains(&want), "missing {want} in\n{out}");
        assert!(!out.contains(&permanent.access_key_id), "{out}");
        assert!(!out.contains(&far.access_key_id), "{out}");
    }
}
