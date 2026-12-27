//! Request limits (design 0014): failed authentications per client IP,
//! per-principal rate limits, and body sizes, against a real server.

use std::collections::HashSet;
use std::sync::Arc;

use base64::Engine;
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::limits::{BodyLimits, Limits, LimitsConfig};
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::{AppState, Catalog, router_with_limits};
use object_store::ObjectStore;
use reqwest::{Client, StatusCode};
use serde_json::Value;

const ADMIN_ID: &str = "LKBOOTSTRAPADMIN0001";
const ADMIN_SECRET: &str = "bootstrap-secret-for-tests-only";
const CI_ID: &str = "LKBOOTSTRAPCIKEY0001";
const CI_SECRET: &str = "ci-secret-for-tests-only";

fn basic(id: &str, secret: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"))
    )
}

/// A server with authentication and `limits`, behind a trusted proxy (the
/// test client), so `X-Forwarded-For` picks the client IP.
async fn start(limits: Option<LimitsConfig>, body: BodyLimits) -> String {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let principals = PrincipalStore::new(store.clone(), "lake");
    principals
        .bootstrap_admin("admin", ADMIN_ID, ADMIN_SECRET)
        .await
        .unwrap();
    principals
        .bootstrap_admin("ci", CI_ID, CI_SECRET)
        .await
        .unwrap();
    let mut auth = Authenticator::new(principals, None, HashSet::new());
    if let Some(cfg) = limits {
        auth = auth.with_limits(Limits::new(LimitsConfig {
            trusted_proxies: vec!["127.0.0.1/32".parse().unwrap()],
            ..cfg
        }));
    }
    let state = Arc::new(AppState {
        catalog: Catalog::new(store, "lake"),
        auth: AuthMode::Enforced(Arc::new(auth)),
    });
    let app = router_with_limits(
        state.clone(),
        Arc::new(ledge_rs_server::audit::Audit::default()),
        body,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

async fn whoami(base: &str, auth: Option<&str>, from: &str) -> reqwest::Response {
    let mut req = Client::new()
        .get(format!("{base}/api/v1/whoami"))
        .header("x-forwarded-for", from);
    if let Some(a) = auth {
        req = req.header("authorization", a);
    }
    req.send().await.unwrap()
}

async fn problem_type(resp: reqwest::Response) -> String {
    assert_eq!(
        resp.headers()["content-type"],
        "application/problem+json",
        "a problem document"
    );
    let body: Value = resp.json().await.unwrap();
    body["type"]
        .as_str()
        .unwrap()
        .rsplit('#')
        .next()
        .unwrap()
        .to_owned()
}

/// A proxy may add its own `X-Forwarded-For` line below the client's, rather
/// than extend it. The client's own line must not decide which address its
/// failures count for, however often it changes it.
#[tokio::test]
async fn a_second_forwarded_for_line_is_read() {
    let base = start(
        Some(LimitsConfig {
            auth_failures_per_minute: 3,
            ..LimitsConfig::default()
        }),
        BodyLimits::default(),
    )
    .await;
    let bad = basic(ADMIN_ID, "not-the-secret");
    let mut statuses = Vec::new();
    for i in 0..5 {
        let resp = Client::new()
            .get(format!("{base}/api/v1/whoami"))
            .header("x-forwarded-for", format!("192.0.2.{i}")) // the client's
            .header("x-forwarded-for", "203.0.113.50") // the proxy's
            .header("authorization", &bad)
            .send()
            .await
            .unwrap();
        statuses.push(resp.status().as_u16());
    }
    assert_eq!(statuses, [401, 401, 401, 429, 429]);
}

/// A client that keeps failing to authenticate is refused before its
/// credentials are checked, so even a correct key gets `429` until the limit
/// recovers. Other clients, and requests without credentials, are unaffected.
#[tokio::test]
async fn failed_authentications_are_limited_per_client_ip() {
    let base = start(
        Some(LimitsConfig {
            auth_failures_per_minute: 3,
            ..LimitsConfig::default()
        }),
        BodyLimits::default(),
    )
    .await;
    let wrong = basic(ADMIN_ID, "not-the-secret");
    let right = basic(ADMIN_ID, ADMIN_SECRET);
    for _ in 0..3 {
        let r = whoami(&base, Some(&wrong), "203.0.113.7").await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
    // the fourth attempt is refused without checking: even the right key
    let r = whoami(&base, Some(&right), "203.0.113.7").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&wait), "Retry-After {wait}");
    assert_eq!(problem_type(r).await, "rate-limited");
    // no credentials: a plain 401, not counted and not refused
    let r = whoami(&base, None, "203.0.113.7").await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    // another client is unaffected
    let r = whoami(&base, Some(&right), "198.51.100.9").await;
    assert_eq!(r.status(), StatusCode::OK);
}

/// #283: an address over its failure budget is refused only where checking
/// would be expensive. A key verified in the last minute (cached) still works
/// from it, so one failing client doesn't lock out everyone behind the same
/// address (an ingress, NAT); a key that would need Argon2 is still refused.
#[tokio::test]
async fn a_limited_address_still_accepts_cached_keys() {
    let base = start(
        Some(LimitsConfig {
            auth_failures_per_minute: 3,
            ..LimitsConfig::default()
        }),
        BodyLimits::default(),
    )
    .await;
    let right = basic(ADMIN_ID, ADMIN_SECRET);
    let r = whoami(&base, Some(&right), "203.0.113.7").await;
    assert_eq!(r.status(), StatusCode::OK, "verified once, now cached");
    let wrong = basic(CI_ID, "not-the-secret");
    for _ in 0..3 {
        let r = whoami(&base, Some(&wrong), "203.0.113.7").await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
    // the cached key costs nothing to check: accepted
    let r = whoami(&base, Some(&right), "203.0.113.7").await;
    assert_eq!(r.status(), StatusCode::OK);
    // an uncached key, right or wrong, would need Argon2: refused
    let r = whoami(&base, Some(&basic(CI_ID, CI_SECRET)), "203.0.113.7").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let r = whoami(&base, Some(&wrong), "203.0.113.7").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
}

/// #283: IPv6 clients are limited per /64, the block a single host or
/// subscriber usually gets, so rotating addresses inside it doesn't help.
#[tokio::test]
async fn ipv6_failures_are_counted_per_64() {
    let base = start(
        Some(LimitsConfig {
            auth_failures_per_minute: 3,
            ..LimitsConfig::default()
        }),
        BodyLimits::default(),
    )
    .await;
    let wrong = basic(ADMIN_ID, "not-the-secret");
    for from in ["2001:db8:1:2::1", "2001:db8:1:2::2", "2001:db8:1:2:ffff::3"] {
        let r = whoami(&base, Some(&wrong), from).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{from}");
    }
    let r = whoami(&base, Some(&wrong), "2001:db8:1:2::99").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "same /64");
    let r = whoami(&base, Some(&wrong), "2001:db8:1:3::1").await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "another /64");
}

/// Each principal has its own budget; exempt principals have none.
#[tokio::test]
async fn principals_are_rate_limited_independently() {
    let base = start(
        Some(LimitsConfig {
            per_second: 0.01,
            burst: 3,
            exempt: HashSet::from(["ci".to_owned()]),
            ..LimitsConfig::default()
        }),
        BodyLimits::default(),
    )
    .await;
    let admin = basic(ADMIN_ID, ADMIN_SECRET);
    for _ in 0..3 {
        assert_eq!(
            whoami(&base, Some(&admin), "203.0.113.7").await.status(),
            StatusCode::OK
        );
    }
    // the limit follows the principal, not the address
    let r = whoami(&base, Some(&admin), "198.51.100.9").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        wait >= 99,
        "a 0.01/s rate recovers one request in 100 s, got {wait}"
    );
    assert_eq!(problem_type(r).await, "rate-limited");
    // ci is exempt
    let ci = basic(CI_ID, CI_SECRET);
    for _ in 0..10 {
        assert_eq!(
            whoami(&base, Some(&ci), "203.0.113.7").await.status(),
            StatusCode::OK
        );
    }
}

/// JSON bodies and objects over their limits get `413` as problem documents,
/// and an object stopped mid-stream leaves nothing behind.
#[tokio::test]
async fn body_limits() {
    let base = start(
        None,
        BodyLimits {
            json: 1024,
            object: Some(1024),
        },
    )
    .await;
    let http = Client::new();
    let admin = basic(ADMIN_ID, ADMIN_SECRET);
    let call = |method: reqwest::Method, path: &str| {
        http.request(method, format!("{base}/api/v1{path}"))
            .header("authorization", &admin)
    };
    let r = call(reqwest::Method::POST, "/repos")
        .json(&serde_json::json!({"name": "sales", "default_branch": "main"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);

    // JSON over 1 KiB
    let big = "x".repeat(2048);
    let r = call(reqwest::Method::POST, "/repos/sales/branches")
        .json(&serde_json::json!({"name": "dev", "pad": big}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(problem_type(r).await, "payload-too-large");

    // objects: within the limit, over it with a length, and over it streamed
    let put = |path: &str| {
        call(
            reqwest::Method::PUT,
            &format!("/repos/sales/branches/dev/objects/{path}"),
        )
    };
    let r = call(reqwest::Method::POST, "/repos/sales/branches")
        .json(&serde_json::json!({"name": "dev"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let r = put("ok.bin").body(vec![0u8; 1024]).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let r = put("big.bin").body(vec![0u8; 1025]).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(problem_type(r).await, "payload-too-large");
    let chunks = futures::stream::iter(
        (0..4).map(|_| Ok::<_, std::io::Error>(bytes::Bytes::from(vec![0u8; 512]))),
    );
    let r = put("streamed.bin")
        .body(reqwest::Body::wrap_stream(chunks))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(problem_type(r).await, "payload-too-large");
    let status: Value = call(reqwest::Method::GET, "/repos/sales/branches/dev/status")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let paths: Vec<&str> = status
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["ok.bin"], "{status}");
}
