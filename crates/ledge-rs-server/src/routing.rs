//! Routing merges to the replica that owns their branch (design 0019,
//! "Several replicas: route each branch to one replica").
//!
//! Each `(repo, branch)` has one **owner** among the replicas, chosen by
//! rendezvous hashing over the peer set. A replica that isn't the owner
//! forwards a merge's raw request (credentials included) to the owner,
//! which authenticates it again: replicas never trust each other's view of
//! the caller. Routing is an optimization only: while peer sets disagree,
//! two replicas may both publish into a branch, and the compare-and-swap
//! keeps that correct.
//!
//! - Peers come from a headless Service's DNS name, re-resolved every 5 s.
//! - Only `POST /api/v1/repos/{repo}/branches/{branch}/merge` is routed.
//! - A forwarded request carries `ledge-forwarded: 1` and is never
//!   forwarded again. Its `X-Forwarded-For` gains the forwarder's view of
//!   the client, which the owner restores, for peers only.
//! - An owner that can't be reached: the merge is handled here. A failure
//!   after the request was sent: `502 storage-error` (it may have landed).

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::error::ApiError;

/// The header that marks a request forwarded by a peer.
pub const FORWARDED: &str = "ledge-forwarded";

/// How often the peer set is resolved again.
const REFRESH: Duration = Duration::from_secs(5);

/// How long to wait for a connection to the owner before handling the
/// merge here.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Largest merge request body forwarded (merge bodies are tiny).
const MAX_BODY: usize = 1024 * 1024;

/// The replicas and this one's address among them.
#[derive(Debug)]
pub struct Routing {
    me: SocketAddr,
    peers: RwLock<Vec<SocketAddr>>,
    http: reqwest::Client,
}

impl Routing {
    /// Routing over a fixed peer set (tests, static deployments). `me` must
    /// be in `peers` for this replica to own any branch.
    ///
    /// # Panics
    /// If the HTTP client can't be built. Forwarding is plain HTTP, so the
    /// client loads no CA certificates: a system without any is fine (#372).
    #[must_use]
    pub fn fixed(me: SocketAddr, peers: Vec<SocketAddr>, timeout: Duration) -> Arc<Self> {
        let http = reqwest::Client::builder()
            // Peers are reached over plain HTTP inside the cluster: no TLS
            // roots needed, and none loaded (a minimal image has none).
            .tls_certs_only([])
            .https_only(false)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(timeout)
            // The owner answers; redirects would only hide its status.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("HTTP client");
        let r = Arc::new(Self {
            me,
            peers: RwLock::new(Vec::new()),
            http,
        });
        r.set_peers(peers);
        r
    }

    /// Routing over the addresses `name` resolves to, each on `port`,
    /// re-resolved every 5 s in the background. `me` is this pod's own
    /// address (`POD_IP`).
    #[must_use]
    pub fn from_dns(name: String, me: SocketAddr, timeout: Duration) -> Arc<Self> {
        let r = Self::fixed(me, Vec::new(), timeout);
        let weak = Arc::downgrade(&r);
        let port = me.port();
        tokio::spawn(async move {
            loop {
                let Some(r) = weak.upgrade() else { return };
                match tokio::net::lookup_host((name.as_str(), port)).await {
                    Ok(addrs) => r.set_peers(addrs.collect()),
                    Err(e) => tracing::warn!(%name, error = %e, "resolving the peers failed"),
                }
                drop(r);
                tokio::time::sleep(REFRESH).await;
            }
        });
        r
    }

    fn set_peers(&self, mut peers: Vec<SocketAddr>) {
        peers.sort_unstable();
        peers.dedup();
        #[allow(clippy::cast_precision_loss)] // a handful of replicas
        metrics::gauge!("ledge_peers").set(peers.len() as f64);
        *self
            .peers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = peers;
    }

    /// The current peer set.
    #[must_use]
    pub fn peers(&self) -> Vec<SocketAddr> {
        self.peers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The replica that owns `(repo, branch)`: the peer with the highest
    /// `BLAKE3(repo, branch, peer)`. `None` without peers.
    #[must_use]
    pub fn owner(&self, repo: &str, branch: &str) -> Option<SocketAddr> {
        owner_of(&self.peers(), repo, branch)
    }

    fn is_peer(&self, ip: IpAddr) -> bool {
        self.peers().iter().any(|p| p.ip() == ip)
    }
}

/// Rendezvous hashing: the peer with the highest score owns the key, so a
/// peer joining or leaving moves only the keys it owns or takes.
fn owner_of(peers: &[SocketAddr], repo: &str, branch: &str) -> Option<SocketAddr> {
    peers.iter().copied().max_by_key(|p| {
        let mut h = blake3::Hasher::new();
        for part in [repo, branch, &p.to_string()] {
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part.as_bytes());
        }
        *h.finalize().as_bytes()
    })
}

/// `(repo, branch)` if `req` is a merge (`POST /api/v1/repos/{repo}/branches/{branch}/merge`).
fn merge_target(req: &Request) -> Option<(String, String)> {
    if req.method() != axum::http::Method::POST {
        return None;
    }
    let mut parts = req.uri().path().strip_prefix("/api/v1/repos/")?.split('/');
    let (repo, branches, branch, merge) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (branches == "branches" && merge == "merge" && parts.next().is_none() && !repo.is_empty())
        .then(|| (repo.to_owned(), branch.to_owned()))
}

/// Middleware: forward a merge to its branch's owner, or let it through.
pub async fn route(State(routing): State<Arc<Routing>>, mut req: Request, next: Next) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    if req.headers().contains_key(FORWARDED) {
        // Forwarded by a peer: restore the client it saw, then serve it here.
        if let Some(p) = peer
            && routing.is_peer(p.ip())
        {
            restore_client(&mut req);
        }
        return next.run(req).await;
    }
    let Some((repo, branch)) = merge_target(&req) else {
        return next.run(req).await;
    };
    match routing.owner(&repo, &branch) {
        Some(owner) if owner != routing.me => forward(&routing, owner, peer, req, next).await,
        _ => next.run(req).await,
    }
}

/// Take the last `X-Forwarded-For` hop (the one the forwarder appended) as
/// the connection's peer, so the audit log and the failed-login limits see
/// the request as the forwarder did.
fn restore_client(req: &mut Request) {
    let Some(xff) = crate::audit::forwarded_for(req.headers()) else {
        return;
    };
    let (rest, last) = match xff.rsplit_once(',') {
        Some((rest, last)) => (Some(rest.trim().to_owned()), last.trim().to_owned()),
        None => (None, xff.trim().to_owned()),
    };
    let Ok(ip) = last.parse::<IpAddr>() else {
        return;
    };
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(ip, 0)));
    match rest.and_then(|r| HeaderValue::from_str(&r).ok()) {
        Some(v) => {
            req.headers_mut().insert("x-forwarded-for", v);
        }
        None => {
            req.headers_mut().remove("x-forwarded-for");
        }
    }
}

/// Hop-by-hop headers, which a forwarder must not pass on.
fn hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

fn copy_headers(from: &HeaderMap, to: &mut HeaderMap) {
    for (k, v) in from {
        if !hop_by_hop(k) {
            to.append(k.clone(), v.clone());
        }
    }
}

async fn forward(
    routing: &Routing,
    owner: SocketAddr,
    peer: Option<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY).await else {
        return ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload-too-large",
            "merge body too large",
        )
        .into_response();
    };
    let path = parts
        .uri
        .path_and_query()
        .map_or_else(|| parts.uri.path().to_owned(), ToString::to_string);
    let mut headers = HeaderMap::new();
    copy_headers(&parts.headers, &mut headers);
    if let Some(p) = peer {
        let xff = match crate::audit::forwarded_for(&parts.headers) {
            Some(prev) => format!("{prev}, {}", p.ip()),
            None => p.ip().to_string(),
        };
        if let Ok(v) = HeaderValue::from_str(&xff) {
            headers.insert("x-forwarded-for", v);
        }
    }
    headers.insert(FORWARDED, HeaderValue::from_static("1"));
    let sent = routing
        .http
        .post(format!("http://{owner}{path}"))
        .headers(headers)
        .body(bytes.clone())
        .send()
        .await;
    let resp = match sent {
        Ok(r) => r,
        Err(e) if e.is_connect() => {
            // The owner is down or unreachable: merge here (correct, just
            // not batched with the owner's merges).
            metrics::counter!("ledge_merge_forwarded_total", "result" => "owner-unreachable")
                .increment(1);
            tracing::warn!(%owner, error = %e, "the branch's owner is unreachable; merging here");
            let req = Request::from_parts(parts, Body::from(bytes));
            return next.run(req).await;
        }
        Err(e) => return failed_after_send(owner, &e),
    };
    let status = resp.status();
    let mut out_headers = HeaderMap::new();
    copy_headers(resp.headers(), &mut out_headers);
    match resp.bytes().await {
        Ok(body) => {
            metrics::counter!("ledge_merge_forwarded_total", "result" => "forwarded").increment(1);
            let mut out = Response::new(Body::from(body));
            *out.status_mut() = status;
            *out.headers_mut() = out_headers;
            out
        }
        Err(e) => failed_after_send(owner, &e),
    }
}

/// The request reached the owner, but its answer didn't come back: the
/// merge may have landed, so promise nothing (`502`, never `503`).
fn failed_after_send(owner: SocketAddr, e: &reqwest::Error) -> Response {
    metrics::counter!("ledge_merge_forwarded_total", "result" => "failed-after-send").increment(1);
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "storage-error",
        format!(
            "forwarding the merge to {owner} failed after it was sent ({e}); it may have landed"
        ),
    )
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peers(n: u16) -> Vec<SocketAddr> {
        (0..n)
            .map(|i| SocketAddr::from(([10, 0, 0, u8::try_from(i).unwrap() + 1], 8080)))
            .collect()
    }

    #[test]
    fn ownership_is_stable_and_a_leaving_peer_moves_only_its_branches() {
        let five = peers(5);
        let four: Vec<_> = five[..4].to_vec();
        let branches: Vec<String> = (0..2000).map(|i| format!("b{i}")).collect();
        let mut moved = 0;
        let mut owned = [0usize; 5];
        for b in &branches {
            let before = owner_of(&five, "repo", b).unwrap();
            assert_eq!(owner_of(&five, "repo", b), Some(before), "deterministic");
            let i = five.iter().position(|p| *p == before).unwrap();
            owned[i] += 1;
            let after = owner_of(&four, "repo", b).unwrap();
            if before != after {
                moved += 1;
                assert_eq!(before, five[4], "only the leaving peer's branches move");
            }
        }
        assert_eq!(moved, owned[4]);
        assert!(owned.iter().all(|&n| n > 300), "spread evenly: {owned:?}");
        assert_eq!(owner_of(&[], "repo", "main"), None);
    }

    #[test]
    fn only_merges_are_routed() {
        let req = |m: &str, p: &str| {
            axum::http::Request::builder()
                .method(m)
                .uri(p)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            merge_target(&req("POST", "/api/v1/repos/sales/branches/main/merge")),
            Some(("sales".into(), "main".into()))
        );
        for (m, p) in [
            ("GET", "/api/v1/repos/sales/branches/main/merge"),
            ("POST", "/api/v1/repos/sales/branches/main/commits"),
            ("POST", "/api/v1/repos/sales/branches/main/merge/x"),
            ("POST", "/api/v1/repos//branches/main/merge"),
        ] {
            assert_eq!(merge_target(&req(m, p)), None, "{m} {p}");
        }
    }

    #[test]
    fn the_forwarders_view_of_the_client_is_restored() {
        let mut req = axum::http::Request::builder()
            .uri("/x")
            .header("x-forwarded-for", "198.51.100.7, 10.0.0.9")
            .body(Body::empty())
            .unwrap();
        restore_client(&mut req);
        let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().unwrap().0;
        assert_eq!(peer.ip().to_string(), "10.0.0.9");
        assert_eq!(req.headers()["x-forwarded-for"], "198.51.100.7");
    }

    /// The lines a request arrived with are one list: restoring the client
    /// keeps every other hop.
    #[test]
    fn every_forwarded_for_line_is_kept() {
        let mut req = axum::http::Request::builder()
            .uri("/x")
            .header("x-forwarded-for", "192.0.2.1")
            .header("x-forwarded-for", "198.51.100.7, 10.0.0.9")
            .body(Body::empty())
            .unwrap();
        restore_client(&mut req);
        let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().unwrap().0;
        assert_eq!(peer.ip().to_string(), "10.0.0.9");
        let left: Vec<_> = req.headers().get_all("x-forwarded-for").iter().collect();
        assert_eq!(left, ["192.0.2.1, 198.51.100.7"]);
    }
}
