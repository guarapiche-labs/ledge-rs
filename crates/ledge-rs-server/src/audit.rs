//! The audit log (design 0012, #31 and #153):
//! - stdout sink: one JSON line per event on the `ledge::audit` tracing target;
//! - storage sink: MAC-chained create-only JSONL batches under
//!   `_ledge/audit/<yyyy-mm-dd>/<replica>/<seq>.jsonl` anchored by the
//!   MAC-sealed manifest `_ledge/audit/streams.json`.
//!
//! Three kinds of event, each with `v` (schema version), `kind` and `time`
//! (Unix milliseconds):
//! - `ref`: a branch or tag moved, reported by core with the request context
//!   ([`ledge_rs_core::RefEvent`]);
//! - `request`: every API and UI request, reads included unless turned off,
//!   and every failed authentication (`principal` is then absent);
//! - `admin`: a successful change to principals, keys, role bindings,
//!   repositories or their settings. Never secrets.

use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::extract::{ConnectInfo, MatchedPath, RawPathParams, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ledge_rs_core::{
    AUDIT_SCHEMA, AuditFilter, AuditKey, AuditWriter, RefEvent, RefObserver, Store,
    read_audit_events,
};
use serde_json::{Map, Value, json};

use crate::identity::Principal;

/// Version of the event schema.
pub const SCHEMA: u32 = AUDIT_SCHEMA;

/// An IPv4 or IPv6 network (`10.0.0.0/8`, `127.0.0.1`, `fd00::/8`, `::1`)
/// whose `X-Forwarded-For` header is trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    /// Whether `ip` belongs to this network.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(cand)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - self.prefix);
                (net.to_bits() & mask) == (cand.to_bits() & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(cand)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - self.prefix);
                (net.to_bits() & mask) == (cand.to_bits() & mask)
            }
            _ => false,
        }
    }
}

impl FromStr for IpNet {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let (addr_str, prefix_opt) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let addr: IpAddr = addr_str
            .parse()
            .map_err(|e| format!("invalid IP address {addr_str:?}: {e}"))?;
        let max = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = match prefix_opt {
            None => max,
            Some(p) => {
                let n: u8 = p
                    .parse()
                    .map_err(|_| format!("invalid CIDR prefix {p:?} in {s:?}"))?;
                if n > max {
                    return Err(format!("CIDR prefix /{n} exceeds /{max} in {s:?}"));
                }
                n
            }
        };
        Ok(Self { addr, prefix })
    }
}

/// Configuration for the object-storage audit sink (`_ledge/audit/`).
#[derive(Clone, Debug)]
pub struct StorageConfig {
    /// Store scoped to the lake/catalog root.
    pub store: Store,
    /// Integrity key derived from `LEDGE_INTEGRITY_KEY`.
    pub key: AuditKey,
    /// Periodic batch flush window (default 5 s).
    pub flush_interval: Duration,
    /// Flush before returning each HTTP response (`LEDGE_AUDIT_STORAGE_SYNC`).
    pub sync: bool,
    /// Optional explicit replica identifier (defaults to `<hostname>-<ulid>`).
    pub replica: Option<String>,
}

/// Configuration of [`Audit`].
#[derive(Clone, Debug)]
pub struct AuditConfig {
    /// Emit JSON lines on the `ledge::audit` tracing target (`LEDGE_AUDIT_LOG`).
    pub log: bool,
    /// Audit read requests too (`LEDGE_AUDIT_READS`).
    pub reads: bool,
    /// Proxies whose `X-Forwarded-For` header is trusted (`LEDGE_AUDIT_TRUSTED_PROXIES`).
    pub trusted_proxies: Vec<IpNet>,
    /// Authoritative object-storage sink (`_ledge/audit/`).
    pub storage: Option<StorageConfig>,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            log: true,
            reads: true,
            trusted_proxies: Vec::new(),
            storage: None,
        }
    }
}

struct StorageSink {
    store: Store,
    writer: AuditWriter,
    flush_interval: Duration,
    sync: bool,
    stopping: AtomicBool,
    stop_notify: tokio::sync::Notify,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl std::fmt::Debug for StorageSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageSink")
            .field("replica", &self.writer.replica())
            .field("flush_interval", &self.flush_interval)
            .field("sync", &self.sync)
            .finish_non_exhaustive()
    }
}

/// Audit sink coordinator shared by [`Catalog`](ledge_rs_core::Catalog), API
/// middleware, UI middleware, and `GET /api/v1/audit`.
#[derive(Debug)]
pub struct Audit {
    log: bool,
    reads: bool,
    trusted_proxies: Vec<IpNet>,
    storage: Option<StorageSink>,
}

impl Default for Audit {
    fn default() -> Self {
        Self::from_config(AuditConfig::default())
    }
}

impl Audit {
    /// Build an [`Audit`] handle without spawning background tasks yet.
    #[must_use]
    pub fn from_config(cfg: AuditConfig) -> Self {
        let storage = cfg.storage.map(|s| StorageSink {
            writer: AuditWriter::new(s.store.clone(), s.key, s.replica),
            store: s.store,
            flush_interval: s.flush_interval.max(Duration::from_millis(50)),
            sync: s.sync,
            stopping: AtomicBool::new(false),
            stop_notify: tokio::sync::Notify::new(),
            task: tokio::sync::Mutex::new(None),
        });
        Self {
            log: cfg.log,
            reads: cfg.reads,
            trusted_proxies: cfg.trusted_proxies,
            storage,
        }
    }

    /// Build an `Arc<Audit>` and start its periodic background flusher when the
    /// storage sink is enabled in buffered (`!sync`) mode.
    pub async fn start(cfg: AuditConfig) -> Arc<Self> {
        let audit = Arc::new(Self::from_config(cfg));
        audit.spawn_flusher().await;
        audit
    }

    /// Start the periodic background flusher if configured and not yet running.
    pub async fn spawn_flusher(self: &Arc<Self>) {
        let Some(s) = &self.storage else {
            return;
        };
        if s.sync {
            return;
        }
        let mut slot = s.task.lock().await;
        if slot.is_some() {
            return;
        }
        let me = Arc::clone(self);
        let interval = s.flush_interval;
        *slot = Some(tokio::spawn(async move {
            while let Some(sink) = &me.storage {
                tokio::select! {
                    () = sink.stop_notify.notified() => break,
                    () = sink.writer.notified() => {},
                    () = tokio::time::sleep(interval) => {},
                }
                if sink.stopping.load(Ordering::Acquire) {
                    break;
                }
                if let Err(e) = me.flush().await {
                    tracing::error!("audit storage flush failed: {e}");
                    metrics::counter!("ledge_audit_flush_errors_total").increment(1);
                }
            }
        }));
    }

    /// Whether the object-storage sink is active.
    #[must_use]
    pub fn storage_enabled(&self) -> bool {
        self.storage.is_some()
    }

    /// Whether synchronous per-request flushing is enabled.
    #[must_use]
    pub fn is_sync(&self) -> bool {
        self.storage.as_ref().is_some_and(|s| s.sync)
    }

    /// Record one event (`ref`, `request` or `admin`) to configured sinks.
    pub fn record(&self, kind: &str, fields: Value) {
        let line = format_event(kind, fields);
        if self.log {
            tracing::info!(target: "ledge::audit", "{line}");
        }
        if let Some(s) = &self.storage {
            s.writer.push_line(line);
        }
    }

    /// Flush any buffered events to object storage now.
    ///
    /// # Errors
    /// Propagates storage write or manifest integrity errors.
    pub async fn flush(&self) -> ledge_rs_core::Result<()> {
        if let Some(s) = &self.storage {
            let written = s.writer.flush().await?;
            if !written.is_empty() {
                metrics::counter!("ledge_audit_batches_written_total")
                    .increment(written.len() as u64);
            }
        }
        Ok(())
    }

    /// Stop the background flusher and flush all remaining buffered events.
    pub async fn shutdown(&self) {
        if let Some(s) = &self.storage {
            s.stopping.store(true, Ordering::Release);
            s.stop_notify.notify_waiters();
            if let Some(handle) = s.task.lock().await.take() {
                let _ = handle.await;
            }
            if let Err(e) = self.flush().await {
                tracing::error!("final audit storage flush on shutdown failed: {e}");
            }
        }
    }

    /// Read matching events from the storage sink (flushing pending buffered
    /// events first so recent operations are immediately visible).
    ///
    /// # Errors
    /// Propagates storage read/flush errors.
    pub async fn query(&self, filter: &AuditFilter) -> ledge_rs_core::Result<(bool, Vec<Value>)> {
        let Some(s) = &self.storage else {
            return Ok((false, Vec::new()));
        };
        if s.writer.pending_len() > 0 {
            self.flush().await?;
        }
        let events = read_audit_events(&s.store, filter).await?;
        Ok((true, events))
    }
}

impl RefObserver for Audit {
    fn ref_moved(&self, event: &RefEvent) {
        self.record("ref", serde_json::to_value(event).unwrap_or(Value::Null));
    }
}

/// Stdout-only [`RefObserver`] (`ledge::audit` tracing target).
#[derive(Debug, Default)]
pub struct LogSink;

impl RefObserver for LogSink {
    fn ref_moved(&self, event: &RefEvent) {
        emit("ref", serde_json::to_value(event).unwrap_or(Value::Null));
    }
}

/// Metadata attached by admin handlers so `admin` audit events record the
/// exact subject and secret-free details (`role`, `scope`, `protected_branches`, …).
#[derive(Clone, Debug)]
pub struct AdminNotice {
    /// Target of the admin operation (principal name, binding subject, repository).
    pub subject: String,
    /// Non-secret structured details.
    pub details: Option<Value>,
}

/// Attach an [`AdminNotice`] to an HTTP response for the audit middleware.
pub fn with_admin_notice<R: IntoResponse>(
    resp: R,
    subject: impl Into<String>,
    details: Option<Value>,
) -> Response {
    let mut resp = resp.into_response();
    resp.extensions_mut().insert(AdminNotice {
        subject: subject.into(),
        details,
    });
    resp
}

/// Metadata attached by `POST .../locations` so the `request` audit event
/// records what could be read (never the signed URLs or signatures themselves;
/// design 0028).
#[derive(Clone, Debug)]
pub struct DirectReadNotice {
    /// Requested ref expression.
    pub reference: String,
    /// Resolved commit id.
    pub commit: String,
    /// Number of located files returned.
    pub files: usize,
    /// First paths located, capped to `audit.maxPaths`.
    pub paths: Vec<String>,
    /// Whether plain bucket URIs were requested instead of presigned URLs.
    pub plain: bool,
}

/// Attach a [`DirectReadNotice`] to an HTTP response for the audit middleware.
pub fn with_direct_read_notice<R: IntoResponse>(resp: R, notice: DirectReadNotice) -> Response {
    let mut resp = resp.into_response();
    resp.extensions_mut().insert(notice);
    resp
}

fn insert_direct_read_notice(fields: &mut Value, notice: Option<&DirectReadNotice>) {
    if let (Some(dr), Value::Object(m)) = (notice, fields) {
        m.insert("ref".into(), dr.reference.clone().into());
        m.insert("commit".into(), dr.commit.clone().into());
        m.insert("files".into(), dr.files.into());
        m.insert("paths".into(), json!(dr.paths));
        m.insert("plain".into(), dr.plain.into());
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn format_event(kind: &str, fields: Value) -> String {
    let mut event = Map::new();
    event.insert("v".into(), SCHEMA.into());
    event.insert("kind".into(), kind.into());
    event.insert("time".into(), now_ms().into());
    if let Value::Object(f) = fields {
        event.extend(f);
    }
    Value::Object(event).to_string()
}

/// Write one event directly to the `ledge::audit` stdout target.
pub fn emit(kind: &str, fields: Value) {
    let line = format_event(kind, fields);
    tracing::info!(target: "ledge::audit", "{line}");
}

/// Every `X-Forwarded-For` hop of a request, in order, as one comma-separated
/// list. A proxy may add its own line below the client's instead of extending
/// it, so all lines count (RFC 9110, section 5.3), and the last one matters
/// most. A line that isn't text stays in the list as an unreadable hop.
#[must_use]
pub fn forwarded_for(headers: &axum::http::HeaderMap) -> Option<String> {
    let lines: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(|v| v.to_str().unwrap_or("unknown"))
        .collect();
    (!lines.is_empty()).then(|| lines.join(", "))
}

/// One hop: an address, or an address with a port, as some proxies write it.
fn hop_ip(hop: &str) -> Option<IpAddr> {
    let hop = hop.trim();
    hop.parse()
        .ok()
        .or_else(|| hop.parse::<SocketAddr>().ok().map(|a| a.ip()))
}

/// Resolve the client IP address from peer `ConnectInfo` and `X-Forwarded-For`
/// ([`forwarded_for`]; believed only when `peer` matches `trusted_proxies`,
/// walking right-to-left). A hop that can't be read ends the walk at the last
/// trusted proxy: whatever is left of it may be the client's invention.
#[must_use]
pub fn resolve_client_ip(
    peer: Option<IpAddr>,
    xff: Option<&str>,
    trusted_proxies: &[IpNet],
) -> Option<String> {
    let peer = peer?;
    let peer_trusted =
        !trusted_proxies.is_empty() && trusted_proxies.iter().any(|net| net.contains(peer));
    if peer_trusted && let Some(header) = xff {
        let mut last = peer;
        for hop in header.rsplit(',') {
            let Some(ip) = hop_ip(hop) else { break };
            last = ip;
            if !trusted_proxies.iter().any(|net| net.contains(ip)) {
                break;
            }
        }
        return Some(last.to_string());
    }
    Some(peer.to_string())
}

/// Requests that are never logged: probes and static assets.
fn quiet(path: &str) -> bool {
    matches!(path, "/healthz" | "/readyz" | "/metrics")
        || path.ends_with("/style.css")
        || path.ends_with("/isotype.svg")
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
/// changes). Install as a route layer alongside `Extension(Arc<Audit>)`.
pub async fn requests(req: Request, next: Next) -> Response {
    use axum::extract::{FromRequestParts as _, OriginalUri};
    let path = req
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| req.uri().path().to_owned(), |u| u.0.path().to_owned());
    let method = req.method().clone();
    if quiet(&path) {
        return next.run(req).await;
    }
    let audit = req
        .extensions()
        .get::<Arc<Audit>>()
        .cloned()
        .unwrap_or_default();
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
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    let xff = forwarded_for(req.headers());
    let client = resolve_client_ip(peer, xff.as_deref(), &audit.trusted_proxies);

    let start = Instant::now();
    let resp = next.run(req).await;
    let status = resp.status();
    let principal = resp.extensions().get::<Principal>();

    // Reads are skipped when turned off, but failed authentication never is.
    let should_record_request =
        !is_read(&method) || audit.reads || status == axum::http::StatusCode::UNAUTHORIZED;
    if should_record_request {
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
        insert_direct_read_notice(&mut fields, resp.extensions().get::<DirectReadNotice>());
        audit.record("request", fields);

        if status.is_success()
            && let Some(action) = admin_action(method.as_str(), &route)
        {
            let notice = resp.extensions().get::<AdminNotice>();
            let subject = notice
                .map(|n| n.subject.clone())
                .or_else(|| param("id"))
                .or_else(|| param("name"))
                .or_else(|| param("repo"));
            let mut admin_fields = json!({
                "request_id": request_id,
                "principal": who,
                "action": action,
                "subject": subject,
            });
            if let (Some(details), Value::Object(m)) =
                (notice.and_then(|n| n.details.clone()), &mut admin_fields)
            {
                m.insert("details".into(), details);
            }
            audit.record("admin", admin_fields);
        }
    }

    if audit.is_sync()
        && let Err(e) = audit.flush().await
    {
        tracing::error!("synchronous audit storage flush failed: {e}");
        metrics::counter!("ledge_audit_flush_errors_total").increment(1);
    }
    resp
}

/// Helper layer installing `Extension(Arc<Audit>)`.
pub fn layer(audit: Arc<Audit>) -> Extension<Arc<Audit>> {
    Extension(audit)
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
        assert!(
            quiet("/healthz")
                && quiet("/ui/style.css")
                && quiet("/ui/isotype.svg")
                && !quiet("/api/v1/repos")
        );
    }

    #[test]
    fn trusted_proxy_xff_walks_right_to_left() {
        let trusted: Vec<IpNet> = vec![
            "10.0.0.0/8".parse().unwrap(),
            "127.0.0.1".parse().unwrap(),
            "fd00::/8".parse().unwrap(),
        ];
        // Untrusted peer: X-Forwarded-For is ignored.
        let untrusted_peer: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(
            resolve_client_ip(Some(untrusted_peer), Some("1.2.3.4"), &trusted),
            Some("203.0.113.9".into())
        );
        // Trusted peer: spoofed leftmost hop is skipped in favor of rightmost non-trusted hop!
        let proxy_peer: IpAddr = "10.1.2.3".parse().unwrap();
        assert_eq!(
            resolve_client_ip(
                Some(proxy_peer),
                Some("1.1.1.1, 198.51.100.42, 10.9.8.7"),
                &trusted
            ),
            Some("198.51.100.42".into())
        );
        // A hop that can't be read ends the walk: what is left of it is the
        // client's own claim.
        for (xff, want) in [
            ("1.1.1.1, unknown", "10.1.2.3"),
            ("1.1.1.1, unknown, 10.9.8.7", "10.9.8.7"),
            ("1.1.1.1, ", "10.1.2.3"),
            // Some proxies add the port.
            ("1.1.1.1, 198.51.100.42:50123", "198.51.100.42"),
            ("1.1.1.1, [2001:db8::7]:443, 10.9.8.7:80", "2001:db8::7"),
        ] {
            assert_eq!(
                resolve_client_ip(Some(proxy_peer), Some(xff), &trusted).as_deref(),
                Some(want),
                "{xff}"
            );
        }
        // IPv6 CIDR matching.
        let v6_proxy: IpAddr = "fd00::1".parse().unwrap();
        assert_eq!(
            resolve_client_ip(Some(v6_proxy), Some("2001:db8::7"), &trusted),
            Some("2001:db8::7".into())
        );
        assert!("10.0.0.0/33".parse::<IpNet>().is_err());
    }
}
