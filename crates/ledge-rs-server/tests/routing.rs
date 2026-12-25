//! Routing merges between replicas (design 0019, "Several replicas"): three
//! servers on one store, each with a fixed peer set. Every merge into a
//! branch is published by that branch's owner, whichever replica it
//! reached; the owner authenticates it; nothing is forwarded twice; an
//! unreachable owner leaves the merge here; a failure after sending is a 502.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use ledge_rs_core::{MergeQueueOptions, QueueObserver};
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::limits::BodyLimits;
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::routing::{FORWARDED, Routing};
use ledge_rs_server::{AppState, Catalog, router_with_routing};
use object_store::ObjectStore;
use reqwest::{Client, StatusCode};
use serde_json::json;

const ADMIN_ID: &str = "LKBOOTSTRAPADMIN0001";
const ADMIN_SECRET: &str = "bootstrap-secret-for-tests-only";

/// Counts the merges a replica published.
#[derive(Debug, Default)]
struct Published(AtomicUsize);

impl QueueObserver for Published {
    fn published(&self, _repo: &str, _branch: &str, merges: usize) {
        self.0.fetch_add(merges, Ordering::SeqCst);
    }
}

struct Cluster {
    addrs: Vec<SocketAddr>,
    published: Vec<Arc<Published>>,
    http: Client,
    auth: Option<String>,
}

/// `n` replicas on one store. `extra` peers are in every peer set but not
/// served (an unreachable owner). With `auth`, every replica enforces
/// access keys, except `open` replicas, which let anyone in.
async fn cluster(n: usize, extra: &[SocketAddr], auth: bool, open: &[usize]) -> Cluster {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    if auth {
        PrincipalStore::new(store.clone(), "lake")
            .bootstrap_admin("admin", ADMIN_ID, ADMIN_SECRET)
            .await
            .unwrap();
    }
    let mut listeners = Vec::new();
    for _ in 0..n {
        listeners.push(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
    }
    let addrs: Vec<SocketAddr> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
    let peers: Vec<SocketAddr> = addrs.iter().chain(extra).copied().collect();
    let mut published = Vec::new();
    for (i, listener) in listeners.into_iter().enumerate() {
        let count = Arc::new(Published::default());
        published.push(count.clone());
        let catalog = Catalog::new(store.clone(), "lake")
            .with_merge_queue(MergeQueueOptions::default(), Some(count));
        let mode = if auth && !open.contains(&i) {
            AuthMode::Enforced(Arc::new(Authenticator::new(
                PrincipalStore::new(store.clone(), "lake"),
                None,
                HashSet::new(),
            )))
        } else {
            AuthMode::None
        };
        let state = Arc::new(AppState {
            catalog,
            auth: mode,
        });
        let routing = Routing::fixed(addrs[i], peers.clone(), Duration::from_secs(40));
        let app = router_with_routing(
            state,
            Arc::new(ledge_rs_server::audit::Audit::default()),
            BodyLimits::default(),
            Some(routing),
        );
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
    }
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{ADMIN_ID}:{ADMIN_SECRET}"))
    );
    Cluster {
        addrs,
        published,
        http: Client::new(),
        auth: auth.then_some(basic),
    }
}

impl Cluster {
    fn req(&self, i: usize, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self
            .http
            .request(method, format!("http://{}/api/v1{path}", self.addrs[i]));
        match &self.auth {
            Some(a) => r.header("authorization", a),
            None => r,
        }
    }

    async fn ok(&self, i: usize, method: reqwest::Method, path: &str, body: serde_json::Value) {
        let resp = self.req(i, method, path).json(&body).send().await.unwrap();
        assert!(
            resp.status().is_success(),
            "{path}: {}",
            resp.text().await.unwrap()
        );
    }

    /// A repository with `runs` run branches, each with one committed file.
    async fn setup(&self, runs: usize) {
        use reqwest::Method;
        self.ok(0, Method::POST, "/repos", json!({"name": "sales"}))
            .await;
        for r in 0..runs {
            let b = format!("run-{r}");
            self.ok(
                0,
                Method::POST,
                "/repos/sales/branches",
                json!({"name": b, "start": "main"}),
            )
            .await;
            let resp = self
                .req(
                    0,
                    Method::PUT,
                    &format!("/repos/sales/branches/{b}/objects/{b}.csv"),
                )
                .body(format!("{b}\n"))
                .send()
                .await
                .unwrap();
            assert!(resp.status().is_success());
            self.ok(
                0,
                Method::POST,
                &format!("/repos/sales/branches/{b}/commits"),
                json!({"message": b}),
            )
            .await;
        }
    }

    async fn merge(&self, i: usize, run: usize) -> reqwest::Response {
        self.req(i, reqwest::Method::POST, "/repos/sales/branches/main/merge")
            .json(&json!({"source": format!("run-{run}")}))
            .send()
            .await
            .unwrap()
    }

    fn published(&self) -> Vec<usize> {
        self.published
            .iter()
            .map(|p| p.0.load(Ordering::SeqCst))
            .collect()
    }

    /// Which replica owns `sales:main`, by the same hash as the servers.
    fn owner(&self, extra: &[SocketAddr]) -> SocketAddr {
        let peers: Vec<SocketAddr> = self.addrs.iter().chain(extra).copied().collect();
        Routing::fixed(self.addrs[0], peers, Duration::from_secs(1))
            .owner("sales", "main")
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merges_sent_to_any_replica_are_published_by_the_owner() {
    let c = cluster(3, &[], false, &[]).await;
    c.setup(12).await;
    let owner = c.addrs.iter().position(|a| *a == c.owner(&[])).unwrap();
    let tasks: Vec<_> = (0..12)
        .map(|r| {
            let i = r % 3;
            let fut = c.merge(i, r);
            async move { fut.await.status() }
        })
        .collect();
    let statuses = futures::future::join_all(tasks).await;
    assert!(statuses.iter().all(StatusCode::is_success), "{statuses:?}");
    let published = c.published();
    assert_eq!(
        published[owner], 12,
        "the owner published every merge: {published:?}"
    );
    assert_eq!(published.iter().sum::<usize>(), 12, "{published:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forwarded_merge_is_authenticated_by_the_owner() {
    // Replica 0 lets anyone in; replica 1 enforces access keys. When replica
    // 1 owns the branch, only its own check can refuse a bad key sent to 0.
    let c = loop {
        let c = cluster(2, &[], true, &[0]).await;
        if c.owner(&[]) == c.addrs[1] {
            break c;
        }
    };
    c.setup(1).await;
    let resp = c
        .http
        .post(format!(
            "http://{}/api/v1/repos/sales/branches/main/merge",
            c.addrs[0]
        ))
        .header("authorization", "Basic bm8tc3VjaDprZXk=") // no-such:key
        .json(&json!({"source": "run-0"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "the owner checked the key"
    );
    assert_eq!(c.published(), vec![0, 0]);
    let ok = c.merge(0, 0).await;
    assert!(ok.status().is_success(), "{}", ok.text().await.unwrap());
    assert_eq!(c.published(), vec![0, 1], "published by the owner");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_marked_forwarded_is_never_forwarded_again() {
    let c = cluster(3, &[], false, &[]).await;
    c.setup(1).await;
    let owner = c.addrs.iter().position(|a| *a == c.owner(&[])).unwrap();
    let other = (owner + 1) % 3;
    let resp = c
        .req(
            other,
            reqwest::Method::POST,
            "/repos/sales/branches/main/merge",
        )
        .header(FORWARDED, "1")
        .json(&json!({"source": "run-0"}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let published = c.published();
    assert_eq!(
        published[other], 1,
        "served where it arrived: {published:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreachable_owner_leaves_the_merge_here() {
    // Dead peers, until one of them owns sales:main. Low ports are never
    // handed out to listeners, so nothing answers there, even with other
    // tests running.
    let mut dead: Vec<SocketAddr> = Vec::new();
    let c = loop {
        let port = u16::try_from(dead.len() + 1).unwrap();
        dead.push(SocketAddr::from(([127, 0, 0, 1], port)));
        let c = cluster(2, &dead, false, &[]).await;
        if dead.contains(&c.owner(&dead)) {
            break c;
        }
    };
    c.setup(2).await;
    for (i, r) in [(0, 0), (1, 1)] {
        let resp = c.merge(i, r).await;
        assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    }
    assert_eq!(
        c.published(),
        vec![1, 1],
        "each replica merged its own request"
    );
}

/// A peer that accepts a connection, reads the request and hangs up.
async fn hang_up_peer() -> SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_after_sending_is_a_502_never_a_503() {
    // Add peers that hang up until one of them owns the branch.
    let mut extra = vec![hang_up_peer().await];
    let c = loop {
        let c = cluster(1, &extra, false, &[]).await;
        if extra.contains(&c.owner(&extra)) {
            break c;
        }
        extra.push(hang_up_peer().await);
    };
    c.setup(1).await;
    let resp = c.merge(0, 0).await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("storage-error") && body.contains("may have landed"),
        "{body}"
    );
}
