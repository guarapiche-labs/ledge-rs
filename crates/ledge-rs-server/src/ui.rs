//! The web UI (`ledge-rs-ui`) at `/ui`, with browser sessions.
//!
//! With authentication on, users sign in with a service-principal access key
//! or an OIDC token; the server then sets a signed, `HttpOnly`,
//! `SameSite=Strict` session cookie. The session is a MAC'd claim
//! (name, admin, kind, expiry, and the OIDC groups that have role bindings
//! at sign-in) keyed by `LEDGE_SESSION_KEY`, so any replica with the same key
//! accepts it. A group binding added later applies from the next sign-in. Without a configured key, a random one is used and
//! sessions end when the process restarts. The UI is read-only.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Form, Router};
use base64::Engine;
use ledge_rs_core::Repo;
use ledge_rs_ui::{RepoSource, Viewer};
use maud::html;
use serde::Deserialize;

use crate::access::{Role, SubjectKind};
use crate::api::AppState;
use crate::identity::{AuthMode, Principal};

const COOKIE: &str = "ledge_session";
const BASE: &str = "/ui";
const SESSION_TTL: Duration = Duration::from_hours(8);

/// UI settings.
#[derive(Clone, Debug)]
pub struct UiConfig {
    /// Key that signs session cookies (32 bytes, derived from the configured secret).
    pub session_key: [u8; 32],
    /// Mark the session cookie `Secure` (HTTPS only).
    pub secure_cookies: bool,
}

impl UiConfig {
    /// Settings with a key derived from `secret`, or a random key if `None`.
    ///
    /// # Panics
    /// If the OS random number generator fails.
    #[must_use]
    pub fn new(secret: Option<&str>, secure_cookies: bool) -> Self {
        let session_key = if let Some(s) = secret {
            blake3::derive_key("ledge-server ui session v1", s.as_bytes())
        } else {
            let mut k = [0u8; 32];
            getrandom::fill(&mut k).expect("OS random number generator");
            k
        };
        Self {
            session_key,
            secure_cookies,
        }
    }
}

struct Source(Arc<AppState>);

/// The repositories one signed-in principal may read (ADR 0008).
struct ScopedSource {
    state: Arc<AppState>,
    principal: Principal,
}

impl ScopedSource {
    async fn can_read(&self, repo: &str) -> ledge_rs_core::Result<bool> {
        match &self.state.auth {
            AuthMode::None => Ok(true),
            AuthMode::Enforced(a) => Ok(a
                .access
                .role(&self.principal, repo)
                .await?
                .is_some_and(|r| r >= Role::Reader)),
        }
    }
}

#[async_trait]
impl RepoSource for ScopedSource {
    async fn repos(&self) -> ledge_rs_core::Result<Vec<String>> {
        let mut out = Vec::new();
        for name in self.state.catalog.list().await? {
            if self.can_read(&name).await? {
                out.push(name);
            }
        }
        Ok(out)
    }
    async fn repo(&self, name: &str) -> ledge_rs_core::Result<Arc<dyn Repo>> {
        if !self.can_read(name).await? {
            return Err(ledge_rs_core::Error::NotFound(format!("repository {name}")));
        }
        Ok(Arc::new(self.state.catalog.get(name).await?))
    }
}

#[async_trait]
impl RepoSource for Source {
    async fn repos(&self) -> ledge_rs_core::Result<Vec<String>> {
        self.0.catalog.list().await
    }
    async fn repo(&self, name: &str) -> ledge_rs_core::Result<Arc<dyn Repo>> {
        Ok(Arc::new(self.0.catalog.get(name).await?))
    }
}

#[derive(Clone)]
struct Sessions {
    state: Arc<AppState>,
    cfg: UiConfig,
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

fn b64(s: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s)
}

impl Sessions {
    fn mac(&self, payload: &str) -> String {
        blake3::keyed_hash(&self.cfg.session_key, payload.as_bytes())
            .to_hex()
            .to_string()
    }

    fn issue(&self, p: &Principal) -> String {
        let payload = format!(
            "{}.{}.{}.{}.{}.{}",
            b64(p.name.as_bytes()),
            u8::from(p.admin),
            p.kind,
            now_ms() + SESSION_TTL.as_millis(),
            b64(p.groups.join("\n").as_bytes()),
            b64(p.key_id.as_deref().unwrap_or_default().as_bytes()),
        );
        format!("{payload}.{}", self.mac(&payload))
    }

    /// The caller's groups that some binding names: the only ones that can
    /// matter, and few enough for a cookie (an identity provider may send hundreds).
    async fn bound_groups(&self, p: &Principal) -> Vec<String> {
        let AuthMode::Enforced(a) = &self.state.auth else {
            return Vec::new();
        };
        if p.groups.is_empty() {
            return Vec::new();
        }
        let Ok(bindings) = a.access.list().await else {
            return Vec::new();
        };
        p.groups
            .iter()
            .filter(|g| {
                bindings
                    .iter()
                    .any(|b| b.subject.kind == SubjectKind::Group && &b.subject.name == *g)
            })
            .cloned()
            .collect()
    }

    /// The principal in a valid, unexpired session cookie.
    fn verify(&self, headers: &HeaderMap) -> Option<Principal> {
        let value = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .find_map(|c| {
                c.trim()
                    .strip_prefix(&format!("{COOKIE}="))
                    .map(str::to_owned)
            })?;
        let (payload, mac) = value.rsplit_once('.')?;
        let expected = self.mac(payload);
        // Compare MACs in constant time.
        if expected.len() != mac.len()
            || expected
                .bytes()
                .zip(mac.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                != 0
        {
            return None;
        }
        let mut parts = payload.split('.');
        let name = parts.next()?;
        let admin = parts.next()? == "1";
        let kind = match parts.next()? {
            "oidc" => "oidc",
            "service" => "service",
            _ => return None,
        };
        let exp: u128 = parts.next()?.parse().ok()?;
        if exp < now_ms() {
            return None;
        }
        let decode = |s: &str| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(s)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
        };
        let groups = decode(parts.next()?)?;
        let groups = groups
            .split('\n')
            .filter(|g| !g.is_empty())
            .map(str::to_owned)
            .collect();
        // Accept both legacy 5-field cookies (no key id) and 6-field cookies.
        let key_id = match parts.next() {
            Some(raw) => {
                let s = decode(raw)?;
                (!s.is_empty()).then_some(s)
            }
            None => None,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Principal {
            name: decode(name)?,
            admin,
            kind,
            groups,
            request_id: None,
            key_id,
            key_expires_ms: None,
        })
    }

    /// Re-check a session's principal against the source of truth: deleted
    /// service principals and revoked or expired keys lose access at once,
    /// the admin flag is current, and an expiring key produces a warning.
    async fn refresh(&self, mut p: Principal) -> Option<(Principal, Option<String>)> {
        let AuthMode::Enforced(a) = &self.state.auth else {
            return Some((p, None));
        };
        if p.kind == "service" {
            let sp = a.principals.get(&p.name).await.ok()?;
            p.admin = sp.admin;
            if let Some(kid) = p.key_id.as_deref() {
                let key = sp.keys.iter().find(|k| k.id == kid)?;
                let now = crate::principals::now_ms();
                if key.is_expired_at(now) {
                    return None;
                }
                p.key_expires_ms = key.expires_ms;
                if let Some(exp) = key.expires_ms
                    && key.expires_within(now, crate::principals::EXPIRY_WARN_WINDOW_MS)
                {
                    let remaining_ms = exp.saturating_sub(now);
                    let day_ms = 86_400_000_i64;
                    let when = if remaining_ms < day_ms {
                        "in less than 1 day".to_owned()
                    } else {
                        let days = remaining_ms.saturating_add(day_ms - 1) / day_ms;
                        if days == 1 {
                            "in 1 day".to_owned()
                        } else {
                            format!("in {days} days")
                        }
                    };
                    let date = ledge_rs_core::format_utc_day(exp);
                    let action = if p.admin {
                        "Create a new key and revoke this one."
                    } else {
                        "Ask an admin to replace this key."
                    };
                    let msg =
                        format!("Your access key {kid} expires {when} ({date} UTC). {action}");
                    return Some((p, Some(msg)));
                }
            }
        } else {
            p.admin = a.admins.contains(&p.name);
        }
        Some((p, None))
    }

    fn cookie(&self, value: &str, max_age: u64) -> String {
        format!(
            "{COOKIE}={value}; Path={BASE}; Max-Age={max_age}; HttpOnly; SameSite=Strict{}",
            if self.cfg.secure_cookies {
                "; Secure"
            } else {
                ""
            }
        )
    }
}

/// Mount the UI at `/ui` on `app` (the API router).
pub fn mount(app: Router, state: Arc<AppState>, cfg: UiConfig) -> Router {
    mount_with_audit(app, state, cfg, Arc::new(crate::audit::Audit::default()))
}

/// Mount the UI at `/ui` on `app` sharing `audit` with the API router.
pub fn mount_with_audit(
    app: Router,
    state: Arc<AppState>,
    cfg: UiConfig,
    audit: Arc<crate::audit::Audit>,
) -> Router {
    let source: Arc<dyn RepoSource> = Arc::new(Source(state.clone()));
    let ui = ledge_rs_ui::router(source, BASE);
    let ui = match &state.auth {
        AuthMode::None => ui.layer(middleware::from_fn(anonymous)),
        AuthMode::Enforced(_) => {
            let sessions = Sessions { state, cfg };
            ui.route_layer(middleware::from_fn_with_state(
                sessions.clone(),
                require_session,
            ))
            .merge(
                Router::new()
                    .route("/login", get(login_form).post(login))
                    .route("/logout", post(logout))
                    .with_state(sessions),
            )
        }
    };
    // UI requests are audited like API requests (design 0012)
    let ui = ui
        .route_layer(middleware::from_fn(crate::audit::requests))
        .layer(crate::audit::layer(audit));
    app.nest(BASE, ui)
        .route("/ui/", get(|| async { Redirect::permanent(BASE) }))
}

async fn anonymous(mut req: Request, next: Next) -> Response {
    req.extensions_mut().insert(Viewer {
        name: "anonymous (auth off)".into(),
        logout: None,
        source: None,
        warning: None,
    });
    let mut resp = next.run(req).await;
    resp.extensions_mut().insert(Principal::anonymous());
    resp
}

async fn require_session(State(s): State<Sessions>, mut req: Request, next: Next) -> Response {
    // Static assets are public: the login page and browser tab favicon use them.
    if matches!(req.uri().path(), "/style.css" | "/isotype.svg") {
        return next.run(req).await;
    }
    let refreshed = match s.verify(req.headers()) {
        Some(p) => s.refresh(p).await,
        None => None,
    };
    if let Some((principal, warning)) = refreshed {
        // A session counts toward its principal's rate limit (design 0014).
        if let AuthMode::Enforced(a) = &s.state.auth
            && let Some(l) = a.limits()
            && let Err(e) = l.check_principal(&principal.name)
        {
            return e.into_response();
        }
        let who = principal.clone();
        req.extensions_mut().insert(Viewer {
            name: principal.name.clone(),
            logout: Some(format!("{BASE}/logout")),
            source: Some(Arc::new(ScopedSource {
                state: s.state.clone(),
                principal,
            })),
            warning,
        });
        let mut resp = next.run(req).await;
        resp.extensions_mut().insert(who); // for the audit log (design 0012)
        resp
    } else {
        let next_url = req
            .uri()
            .path_and_query()
            .map_or(String::new(), |p| format!("{BASE}{p}"));
        let q = url_encode(&next_url);
        Redirect::to(&format!("{BASE}/login?next={q}")).into_response()
    }
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Only same-site, absolute-path redirects after login.
fn safe_next(next: Option<&str>) -> String {
    match next {
        Some(n) if n.starts_with(BASE) && !n.starts_with("//") && !n.contains('\\') => n.to_owned(),
        _ => BASE.to_owned(),
    }
}

#[derive(Deserialize)]
struct NextQuery {
    next: Option<String>,
}

fn login_page(next: &str, error: Option<&str>) -> maud::Html {
    ledge_rs_ui::standalone_page(
        "Sign in",
        &format!("{BASE}/style.css"),
        &html! {
            main.login {
                h1 { "Sign in to ledge" }
                p.sub { "Use a service-principal access key, or paste an OIDC token." }
                @if let Some(e) = error { div.notice.error { (e) } }
                form method="post" action={ (BASE) "/login" } {
                    input type="hidden" name="next" value=(next);
                    label for="id" { "Access key id" }
                    input id="id" name="access_key_id" autocomplete="username";
                    label for="secret" { "Secret" }
                    input id="secret" name="secret" type="password" autocomplete="current-password";
                    label for="token" { "or OIDC token" }
                    input id="token" name="token" type="password";
                    button.primary type="submit" { "Sign in" }
                }
            }
        },
    )
}

async fn login_form(Query(q): Query<NextQuery>) -> maud::Html {
    login_page(&safe_next(q.next.as_deref()), None)
}

#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    access_key_id: String,
    #[serde(default)]
    secret: String,
    #[serde(default)]
    token: String,
    next: Option<String>,
}

async fn login(
    State(s): State<Sessions>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    headers: HeaderMap,
    Form(f): Form<LoginForm>,
) -> Response {
    let next = safe_next(f.next.as_deref());
    let AuthMode::Enforced(auth) = &s.state.auth else {
        return Redirect::to(&next).into_response();
    };
    // The same failed-authentication limit as the API (design 0014).
    let ip = auth.limits().map_or_else(String::new, |l| {
        let xff = crate::audit::forwarded_for(&headers);
        l.client_ip(peer.map(|Extension(c)| c.0.ip()), xff.as_deref())
    });
    let header = if f.token.trim().is_empty() {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!(
                "{}:{}",
                f.access_key_id.trim(),
                f.secret
            ))
        )
    } else {
        format!("Bearer {}", f.token.trim())
    };
    match auth.authenticate_from(Some(&header), &ip).await {
        Ok(mut p) => {
            tracing::info!(principal = %p.name, "ui sign-in");
            p.groups = s.bound_groups(&p).await;
            let cookie = s.cookie(&s.issue(&p), SESSION_TTL.as_secs());
            let mut resp = (
                StatusCode::SEE_OTHER,
                [(header::LOCATION, next), (header::SET_COOKIE, cookie)],
            )
                .into_response();
            resp.extensions_mut().insert(p);
            resp
        }
        Err(e) if e.status == StatusCode::TOO_MANY_REQUESTS => {
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                login_page(&next, Some("Too many failed sign-ins. Try again later.")),
            )
                .into_response();
            if let Some(secs) = e.retry_after {
                resp.headers_mut().insert(header::RETRY_AFTER, secs.into());
            }
            resp
        }
        Err(_) => (
            StatusCode::UNAUTHORIZED,
            login_page(&next, Some("Invalid credentials.")),
        )
            .into_response(),
    }
}

async fn logout(State(s): State<Sessions>) -> Response {
    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, format!("{BASE}/login")),
            (header::SET_COOKIE, s.cookie("", 0)),
        ],
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn sessions() -> Sessions {
        let store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let state = Arc::new(AppState {
            catalog: ledge_rs_core::Catalog::new(store, "lake"),
            auth: AuthMode::None,
        });
        Sessions {
            state,
            cfg: UiConfig::new(Some("unit-test-secret"), false),
        }
    }

    fn headers_with_cookie(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("{COOKIE}={value}")).unwrap(),
        );
        h
    }

    #[test]
    fn session_cookie_accepts_legacy_5_field_and_6_field_formats() {
        let s = sessions();
        let exp = now_ms() + 60_000;
        let legacy_payload = format!("{}.1.service.{exp}.{}", b64(b"alice"), b64(b""));
        let legacy_cookie = format!("{legacy_payload}.{}", s.mac(&legacy_payload));
        let p = s.verify(&headers_with_cookie(&legacy_cookie)).unwrap();
        assert_eq!(p.name, "alice");
        assert!(p.admin);
        assert_eq!(p.key_id, None);

        let issued = s.issue(&Principal {
            name: "bob".into(),
            admin: false,
            kind: "service",
            groups: Vec::new(),
            request_id: None,
            key_id: Some("LKTESTKEY00000000001".into()),
            key_expires_ms: None,
        });
        let p2 = s.verify(&headers_with_cookie(&issued)).unwrap();
        assert_eq!(p2.name, "bob");
        assert_eq!(p2.key_id.as_deref(), Some("LKTESTKEY00000000001"));

        let bad_payload = format!("{legacy_payload}.{}.{}", b64(b"k"), b64(b"extra"));
        let bad_cookie = format!("{bad_payload}.{}", s.mac(&bad_payload));
        assert!(s.verify(&headers_with_cookie(&bad_cookie)).is_none());
    }
}
