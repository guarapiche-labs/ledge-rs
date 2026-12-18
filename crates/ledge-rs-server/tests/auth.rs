//! Authentication: service principals with access keys, OIDC bearer tokens, admin gating.
#![allow(clippy::too_many_lines, clippy::needless_pass_by_value)] // end-to-end stories

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use axum::Json;
use axum::routing::get;
use base64::Engine;
use jsonwebtoken::jwk::{Jwk, JwkSet};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::oidc::{Oidc, OidcConfig};
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::{AppState, Catalog, router};
use object_store::ObjectStore;
use reqwest::{Client, StatusCode};
use rsa::pkcs8::EncodePrivateKey;
use serde_json::{Value, json};

const ADMIN_ID: &str = "LKBOOTSTRAPADMIN0001";
const ADMIN_SECRET: &str = "bootstrap-secret-for-tests-only";
const AUD: &str = "ledge";

/// One RSA key for all tests (generation is slow).
fn rsa_key() -> &'static (EncodingKey, Jwk) {
    static KEY: OnceLock<(EncodingKey, Jwk)> = OnceLock::new();
    KEY.get_or_init(|| {
        let private = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
        let pem = private.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).unwrap();
        let enc = EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
        let mut jwk = Jwk::from_encoding_key(&enc, Algorithm::RS256).unwrap();
        jwk.common.key_id = Some("k1".into());
        (enc, jwk)
    })
}

/// A minimal OIDC issuer: discovery document + JWKS.
async fn start_issuer() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let b = base.clone();
    let app = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let b = b.clone();
                async move { Json(json!({"issuer": b, "jwks_uri": format!("{b}/jwks")})) }
            }),
        )
        .route(
            "/jwks",
            get(|| async {
                Json(JwkSet {
                    keys: vec![rsa_key().1.clone()],
                })
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn token(issuer: &str, claims: Value, alg: Algorithm, kid: &str) -> String {
    let mut h = Header::new(alg);
    h.kid = Some(kid.into());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut c =
        json!({"iss": issuer, "aud": AUD, "sub": "subject-1", "iat": now, "exp": now + 600});
    for (k, v) in claims.as_object().unwrap() {
        c[k] = v.clone();
    }
    let key = match alg {
        Algorithm::HS256 => EncodingKey::from_secret(b"guessable").unwrap(),
        _ => rsa_key().0.clone(),
    };
    jsonwebtoken::encode(&h, &c, &key).unwrap()
}

struct Env {
    base: String,
    issuer: String,
    http: Client,
    store: Arc<dyn ObjectStore>,
}

async fn start_server(store: Arc<dyn ObjectStore>, issuer: &str) -> String {
    let principals = PrincipalStore::new(store.clone(), "lake");
    principals
        .bootstrap_admin("admin", ADMIN_ID, ADMIN_SECRET)
        .await
        .unwrap();
    let oidc = Oidc::new(OidcConfig {
        issuers: vec![issuer.to_owned()],
        audience: AUD.into(),
        name_claim: "email".into(),
    });
    let auth = Authenticator::new(
        principals,
        Some(oidc),
        HashSet::from(["alice@example.com".to_owned()]),
    );
    let state = Arc::new(AppState {
        catalog: Catalog::new(store, "lake"),
        auth: AuthMode::Enforced(Arc::new(auth)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    format!("http://{addr}")
}

impl Env {
    async fn new() -> Self {
        let issuer = start_issuer().await;
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let base = start_server(store.clone(), &issuer).await;
        Self {
            base,
            issuer,
            http: Client::new(),
            store,
        }
    }
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        auth: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = self.http.request(method, format!("{}{path}", self.base));
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let st = resp.status();
        let text = resp.text().await.unwrap();
        (
            st,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
}

fn basic(id: &str, secret: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"))
    )
}

#[tokio::test]
async fn requests_need_credentials() {
    let e = Env::new().await;
    let resp = e
        .http
        .get(format!("{}/api/v1/whoami", e.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(
        resp.headers()["www-authenticate"]
            .to_str()
            .unwrap()
            .contains("Bearer")
    );
    assert_eq!(resp.headers()["content-type"], "application/problem+json");
    // probes stay open
    assert_eq!(
        e.http
            .get(format!("{}/healthz", e.base))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    for bad in [
        "Basic !!!",
        "Basic Zm9v",
        "Token x",
        &basic(ADMIN_ID, "wrong-secret-xxxxxxxx"),
        &basic("LKNOSUCHKEY000000001", "x"),
    ] {
        assert_eq!(
            e.call(reqwest::Method::GET, "/api/v1/whoami", Some(bad), None)
                .await
                .0,
            StatusCode::UNAUTHORIZED,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn service_principals_and_admin_gating() {
    let e = Env::new().await;
    let admin = basic(ADMIN_ID, ADMIN_SECRET);
    let (_, me) = e
        .call(reqwest::Method::GET, "/api/v1/whoami", Some(&admin), None)
        .await;
    assert_eq!(
        me,
        json!({"name": "admin", "admin": true, "kind": "service",
               "roles": [{"scope": "*", "role": "admin"}]})
    );

    // admin creates a non-admin CI identity with a key
    let (st, _) = e
        .call(
            reqwest::Method::POST,
            "/api/v1/principals",
            Some(&admin),
            Some(json!({"name": "ci"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, key) = e
        .call(
            reqwest::Method::POST,
            "/api/v1/principals/ci/keys",
            Some(&admin),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let ci = basic(
        key["access_key_id"].as_str().unwrap(),
        key["secret"].as_str().unwrap(),
    );
    let (_, listed) = e
        .call(
            reqwest::Method::GET,
            "/api/v1/principals/ci",
            Some(&admin),
            None,
        )
        .await;
    assert_eq!(listed["keys"][0]["id"], key["access_key_id"]);
    assert!(
        listed.to_string().find("secret").is_none(),
        "secrets are never listed"
    );

    // ci has no role anywhere yet: it can't create repositories, and can't see lake1
    let (st, _) = e
        .call(
            reqwest::Method::POST,
            "/api/v1/repos",
            Some(&ci),
            Some(json!({"name": "lake1"})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = e
        .call(
            reqwest::Method::POST,
            "/api/v1/repos",
            Some(&admin),
            Some(json!({"name": "lake1"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, _) = e
        .call(reqwest::Method::GET, "/api/v1/repos/lake1", Some(&ci), None)
        .await;
    assert_eq!(
        st,
        StatusCode::NOT_FOUND,
        "unreadable repositories are hidden"
    );
    let (_, listed) = e
        .call(reqwest::Method::GET, "/api/v1/repos", Some(&ci), None)
        .await;
    assert_eq!(listed, json!([]));

    // the admin grants ci `writer` on lake1
    let (st, grant) = e
        .call(
            reqwest::Method::POST,
            "/api/v1/access",
            Some(&admin),
            Some(json!({"subject": {"kind": "service", "name": "ci"}, "role": "writer", "scope": "lake1"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{grant}");
    let (_, listed) = e
        .call(reqwest::Method::GET, "/api/v1/repos", Some(&ci), None)
        .await;
    assert_eq!(listed, json!(["lake1"]));

    // ci works with data and is recorded as committer...
    e.call(
        reqwest::Method::POST,
        "/api/v1/repos/lake1/branches",
        Some(&ci),
        Some(json!({"name": "run"})),
    )
    .await;
    let put = e
        .http
        .put(format!(
            "{}/api/v1/repos/lake1/branches/run/objects/x",
            e.base
        ))
        .header("authorization", &ci)
        .body("1")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::CREATED);
    let (_, c) = e
        .call(
            reqwest::Method::POST,
            "/api/v1/repos/lake1/branches/run/commits",
            Some(&ci),
            Some(json!({"message": "m", "author": "alice@example.com"})),
        )
        .await;
    assert_eq!(
        (c["committer"].as_str(), c["author"].as_str()),
        (Some("ci"), Some("alice@example.com"))
    );

    // ...but cannot do admin things
    for (m, path, body) in [
        (reqwest::Method::GET, "/api/v1/principals", None),
        (
            reqwest::Method::POST,
            "/api/v1/principals",
            Some(json!({"name": "evil", "admin": true})),
        ),
        (reqwest::Method::POST, "/api/v1/principals/ci/keys", None),
        (reqwest::Method::GET, "/api/v1/access", None),
        (
            reqwest::Method::POST,
            "/api/v1/access",
            Some(json!({"subject": {"kind": "service", "name": "ci"}, "role": "admin"})),
        ),
        (
            reqwest::Method::PUT,
            "/api/v1/repos/lake1/settings",
            Some(json!({"protected_branches": []})),
        ),
        (reqwest::Method::DELETE, "/api/v1/repos/lake1", None),
        (
            reqwest::Method::POST,
            "/api/v1/repos/lake1/gc",
            Some(json!({})),
        ),
    ] {
        let (st, p) = e.call(m.clone(), path, Some(&ci), body).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{m} {path}: {p}");
        assert_eq!(p["title"], "forbidden");
    }

    // keys survive a restart (a second replica on the same bucket accepts them)
    let other = start_server(e.store.clone(), &e.issuer).await;
    let resp = e
        .http
        .get(format!("{other}/api/v1/whoami"))
        .header("authorization", &ci)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // revocation is immediate on this replica
    let path = format!(
        "/api/v1/principals/ci/keys/{}",
        key["access_key_id"].as_str().unwrap()
    );
    assert_eq!(
        e.call(reqwest::Method::DELETE, &path, Some(&admin), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call(reqwest::Method::GET, "/api/v1/whoami", Some(&ci), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn oidc_tokens() {
    let e = Env::new().await;
    let bearer = |t: String| format!("Bearer {t}");
    let alice = bearer(token(
        &e.issuer,
        json!({"email": "alice@example.com"}),
        Algorithm::RS256,
        "k1",
    ));
    let (st, me) = e
        .call(reqwest::Method::GET, "/api/v1/whoami", Some(&alice), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(
        me,
        json!({"name": "alice@example.com", "admin": true, "kind": "oidc",
               "roles": [{"scope": "*", "role": "admin"}]})
    );
    let bob = bearer(token(
        &e.issuer,
        json!({"email": "bob@example.com"}),
        Algorithm::RS256,
        "k1",
    ));
    assert_eq!(
        e.call(reqwest::Method::GET, "/api/v1/whoami", Some(&bob), None)
            .await
            .1["admin"],
        false
    );
    assert_eq!(
        e.call(reqwest::Method::GET, "/api/v1/principals", Some(&bob), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let sub_only = bearer(token(&e.issuer, json!({}), Algorithm::RS256, "k1"));
    assert_eq!(
        e.call(
            reqwest::Method::GET,
            "/api/v1/whoami",
            Some(&sub_only),
            None
        )
        .await
        .1["name"],
        "subject-1"
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut tampered = token(
        &e.issuer,
        json!({"email": "bob@example.com"}),
        Algorithm::RS256,
        "k1",
    );
    let parts: Vec<&str> = tampered.split('.').collect();
    let evil_claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({"iss": e.issuer, "aud": AUD, "sub": "x", "exp": now + 600, "email": "alice@example.com"}).to_string(),
    );
    tampered = format!("{}.{}.{}", parts[0], evil_claims, parts[2]);
    for (why, t) in [
        (
            "wrong audience",
            token(&e.issuer, json!({"aud": "other"}), Algorithm::RS256, "k1"),
        ),
        (
            "expired",
            token(
                &e.issuer,
                json!({"exp": now - 3600}),
                Algorithm::RS256,
                "k1",
            ),
        ),
        (
            "not yet valid",
            token(
                &e.issuer,
                json!({"nbf": now + 3600}),
                Algorithm::RS256,
                "k1",
            ),
        ),
        (
            "untrusted issuer",
            token("https://evil.example", json!({}), Algorithm::RS256, "k1"),
        ),
        (
            "symmetric algorithm",
            token(&e.issuer, json!({}), Algorithm::HS256, "k1"),
        ),
        (
            "unknown key",
            token(&e.issuer, json!({}), Algorithm::RS256, "k2"),
        ),
        ("tampered claims", tampered),
        ("garbage", "not.a.jwt".into()),
    ] {
        let (st, p) = e
            .call(
                reqwest::Method::GET,
                "/api/v1/whoami",
                Some(&bearer(t)),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{why}: {p}");
    }
}

/// Several replicas start at once and all bootstrap the same admin: every one
/// must succeed (found by the kind e2e test: a replica crashed once on startup).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_bootstrap_is_idempotent() {
    for trial in 0..8 {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let results = futures::future::join_all((0..8).map(|_| {
            let p = PrincipalStore::new(store.clone(), "lake");
            async move { p.bootstrap_admin("admin", ADMIN_ID, ADMIN_SECRET).await }
        }))
        .await;
        for r in &results {
            assert!(r.is_ok(), "trial {trial}: {r:?}");
        }
        let p = PrincipalStore::new(store.clone(), "lake");
        let admin = p.get("admin").await.unwrap();
        assert_eq!(admin.keys.len(), 1, "trial {trial}: exactly one key");
        assert!(p.verify(ADMIN_ID, ADMIN_SECRET).await.unwrap().is_some());
    }
}
