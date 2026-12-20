//! The audit log (design 0012, #31): one JSON line per event on the
//! `ledge::audit` tracing target, which goes to stdout and from there to the
//! cluster's log pipeline. The storage sink inside the lake is #153.
//!
//! Three kinds of event, each with `v` (schema version), `kind` and `time`
//! (Unix milliseconds):
//! - `ref`: a branch or tag moved, reported by core with the request context
//!   ([`ledge_rs_core::RefEvent`]);
//! - `request`: every API and UI request, reads included unless turned off,
//!   and every failed authentication (`principal` is then absent);
//! - `admin`: a successful change to principals, keys, role bindings,
//!   repositories or their settings. Never secrets.

use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::Instant;

use axum::extract::{ConnectInfo, MatchedPath, RawPathParams, Request};
use axum::middleware::Next;
use axum::response::Response;
use ledge_rs_core::{RefEvent, RefObserver};
use serde_json::{Map, Value, json};

use crate::identity::Principal;

/// Version of the event schema.
pub const SCHEMA: u32 = 1;

/// Process-wide audit settings, set once at startup.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// Log read requests too (`LEDGE_AUDIT_READS`).
    pub reads: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { reads: true }
    }
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// Set the audit settings (first call wins).
pub fn configure(settings: Settings) {
    let _ = SETTINGS.set(settings);
}

fn settings() -> Settings {
    SETTINGS.get().copied().unwrap_or_default()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Write one event: `{"v":1,"kind":…,"time":…, …fields}`.
pub fn emit(kind: &str, fields: Value) {
    let mut event = Map::new();
    event.insert("v".into(), SCHEMA.into());
    event.insert("kind".into(), kind.into());
    event.insert("time".into(), now_ms().into());
    if let Value::Object(f) = fields {
        event.extend(f);
    }
    let line = Value::Object(event).to_string();
    tracing::info!(target: "ledge::audit", "{line}");
}

/// The log sink for ref events from core.
#[derive(Debug, Default)]
pub struct LogSink;

impl RefObserver for LogSink {
    fn ref_moved(&self, event: &RefEvent) {
        emit("ref", serde_json::to_value(event).unwrap_or(Value::Null));
    }
}

/// Requests that are never logged: probes and static assets.
fn quiet(path: &str) -> bool {
    matches!(path, "/healthz" | "/readyz" | "/metrics") || path.ends_with("/style.css")
}

fn is_read(method: &axum::http::Method) -> bool {
    matches!(
        *method,
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    )
}

/// Admin actions by method and route template (design 0012, `admin` events).
fn admin_action(method: &str, route: &str) -> Option<&'static str> {
    let r = route.strip_prefix("/api/v1").unwrap_or(route);
    Some(match (method, r) {
        ("POST", "/principals") => "principal.create",
        ("DELETE", "/principals/{name}") => "principal.delete",
        ("POST", "/principals/{name}/keys") => "key.create",
        ("DELETE", "/principals/{name}/keys/{id}") => "key.delete",
        ("POST", "/access") => "binding.grant",
        ("DELETE", "/access/{id}") => "binding.revoke",
        ("POST", "/repos") => "repo.create",
        ("DELETE", "/repos/{repo}") => "repo.delete",
        ("PUT", "/repos/{repo}/settings") => "settings.update",
        _ => return None,
    })
}

/// Middleware: `request` events (and `admin` events for successful admin
/// changes). Install as a route layer, so the route template is known.
pub async fn requests(req: Request, next: Next) -> Response {
    use axum::extract::FromRequestParts as _;
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    if quiet(&path) {
        return next.run(req).await;
    }
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| path.clone(), |m| m.as_str().to_owned());
    let (mut parts, body) = req.into_parts();
    let params: Vec<(String, String)> = RawPathParams::from_request_parts(&mut parts, &())
        .await
        .map_or_else(
            |_| Vec::new(),
            |p| {
                p.iter()
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect()
            },
        );
    let req = Request::from_parts(parts, body);
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let client = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip().to_string());
    let start = Instant::now();
    let resp = next.run(req).await;
    let status = resp.status();
    let principal = resp.extensions().get::<Principal>();
    // reads are skipped when turned off, but failed authentication never is
    if is_read(&method) && !settings().reads && status != axum::http::StatusCode::UNAUTHORIZED {
        return resp;
    }
    let who = principal.map(|p| json!({"name": p.name, "kind": p.kind, "admin": p.admin}));
    let param = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let mut fields = json!({
        "request_id": request_id,
        "principal": who,
        "method": method.as_str(),
        "route": route,
        "path": path,
        "repo": param("repo"),
        "status": status.as_u16(),
        "duration_ms": u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
    });
    if let (Some(c), Value::Object(m)) = (client, &mut fields) {
        m.insert("client".into(), c.into());
    }
    emit("request", fields);
    if status.is_success()
        && let Some(action) = admin_action(method.as_str(), &route)
    {
        let subject = param("id")
            .or_else(|| param("name"))
            .or_else(|| param("repo"));
        emit(
            "admin",
            json!({"request_id": request_id, "principal": who, "action": action, "subject": subject}),
        );
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_actions_by_route() {
        assert_eq!(
            admin_action("POST", "/api/v1/access"),
            Some("binding.grant")
        );
        assert_eq!(
            admin_action("PUT", "/api/v1/repos/{repo}/settings"),
            Some("settings.update")
        );
        assert_eq!(admin_action("GET", "/api/v1/access"), None);
        assert!(quiet("/healthz") && quiet("/ui/style.css") && !quiet("/api/v1/repos"));
    }
}
