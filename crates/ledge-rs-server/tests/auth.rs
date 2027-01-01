//! Authentication: service principals with access keys, OIDC bearer tokens, admin gating.
#![allow(clippy::too_many_lines, clippy::needless_pass_by_value)] // end-to-end stories

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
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
        let private = <rsa::PrivateKey as rsa::Generate>::generate(); // 2048-bit default modulus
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
        groups_claim: "groups".into(),
        ca_pem: None,
        discovery_token_file: None,
    })
    .unwrap();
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
    let app = ledge_rs_server::ui::mount(
        router(state.clone()),
        state,
        ledge_rs_server::ui::UiConfig::new(Some("test-key"), false),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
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
        json!({"name": "admin", "admin": true, "kind": "service", "groups": [],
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
        json!({"name": "alice@example.com", "admin": true, "kind": "oidc", "groups": [],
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

/// Role bindings to OIDC groups (#29): the groups claim grants access, on
/// the API and in UI sessions; other groups and group-less users get nothing.
#[tokio::test]
async fn oidc_groups_grant_roles() {
    use reqwest::Method as M;
    let e = Env::new().await;
    let admin = basic(ADMIN_ID, ADMIN_SECRET);
    for name in ["silver", "gold"] {
        let (st, _) = e
            .call(
                M::POST,
                "/api/v1/repos",
                Some(&admin),
                Some(json!({"name": name})),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED);
    }
    let (st, _) = e
        .call(
            M::POST,
            "/api/v1/access",
            Some(&admin),
            Some(json!({"subject": {"kind": "group", "name": "data-eng"}, "role": "writer", "scope": "silv*"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let as_user = |claims: Value| {
        format!(
            "Bearer {}",
            token(&e.issuer, claims, Algorithm::RS256, "k1")
        )
    };
    // list form, with unrelated groups
    let bob = as_user(json!({"email": "bob@example.com", "groups": ["staff", "data-eng"]}));
    let (_, me) = e.call(M::GET, "/api/v1/whoami", Some(&bob), None).await;
    assert_eq!(me["groups"], json!(["data-eng", "staff"]));
    assert_eq!(me["roles"], json!([{"scope": "silv*", "role": "writer"}]));
    let (_, repos) = e.call(M::GET, "/api/v1/repos", Some(&bob), None).await;
    assert_eq!(repos.as_array().map(Vec::len), Some(1), "{repos}");
    let (st, _) = e
        .call(
            M::POST,
            "/api/v1/repos/silver/branches",
            Some(&bob),
            Some(json!({"name": "feature"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "writer through the group");
    assert_eq!(
        e.call(M::GET, "/api/v1/repos/gold", Some(&bob), None)
            .await
            .0,
        StatusCode::NOT_FOUND,
        "outside the scope"
    );
    // single-string form
    let solo = as_user(json!({"email": "solo@example.com", "groups": "data-eng"}));
    assert_eq!(
        e.call(M::GET, "/api/v1/repos/silver", Some(&solo), None)
            .await
            .0,
        StatusCode::OK
    );
    // another group, or none: nothing
    for claims in [
        json!({"email": "carol@example.com", "groups": ["marketing"]}),
        json!({"email": "dave@example.com"}),
    ] {
        let t = as_user(claims);
        assert_eq!(
            e.call(M::GET, "/api/v1/repos/silver", Some(&t), None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }

    // UI sessions keep the bound groups
    let c = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let raw = bob.trim_start_matches("Bearer ");
    let res = c
        .post(format!("{}/ui/login", e.base))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("token={raw}&next=%2Fui"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let cookie = res.headers()["set-cookie"].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap().to_owned();
    let page = c
        .get(format!("{}/ui", e.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("silver") && !page.contains("gold"), "{page}");
    let res = c
        .get(format!("{}/ui/r/silver", e.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

/// #20: an issuer that, like the Kubernetes API server, only serves
/// discovery and JWKS to authenticated callers.
async fn start_private_issuer(secret: &'static str) -> String {
    use axum::http::{HeaderMap, StatusCode};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let b = base.clone();
    let authorized = move |h: &HeaderMap| {
        h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {secret}"))
    };
    let app = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move |h: HeaderMap| {
                let b = b.clone();
                async move {
                    if !authorized(&h) {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    Ok(Json(json!({"issuer": b, "jwks_uri": format!("{b}/jwks")})))
                }
            }),
        )
        .route(
            "/jwks",
            get(move |h: HeaderMap| async move {
                if !authorized(&h) {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                Ok(Json(JwkSet {
                    keys: vec![rsa_key().1.clone()],
                }))
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn oidc_discovery_with_a_bearer_token_file() {
    let issuer = start_private_issuer("sa-token").await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token");
    let cfg = |token_file: Option<std::path::PathBuf>| OidcConfig {
        issuers: vec![issuer.clone()],
        audience: AUD.into(),
        name_claim: "email".into(),
        groups_claim: String::new(),
        ca_pem: None,
        discovery_token_file: token_file,
    };
    let jwt = token(
        &issuer,
        json!({"sub": "system:serviceaccount:e2e:client"}),
        Algorithm::RS256,
        "k1",
    );

    // without the token, discovery is refused, so no token validates
    let anon = Oidc::new(cfg(None)).unwrap();
    assert!(anon.warm_up().await.is_err());
    assert!(anon.validate(&jwt).await.is_err());

    // with it (trailing newline as in mounted files; re-read on every fetch)
    std::fs::write(&file, "sa-token\n").unwrap();
    let oidc = Oidc::new(cfg(Some(file.clone()))).unwrap();
    oidc.warm_up().await.unwrap();
    let id = oidc.validate(&jwt).await.unwrap();
    assert_eq!(id.name, "system:serviceaccount:e2e:client"); // no email claim: falls back to sub

    // a missing token file is an error, not an anonymous fetch
    let gone = Oidc::new(cfg(Some(dir.path().join("missing")))).unwrap();
    assert!(
        gone.warm_up()
            .await
            .unwrap_err()
            .contains("discovery token")
    );
}

#[test]
fn oidc_ca_bundle_must_hold_a_certificate() {
    let cfg = OidcConfig {
        issuers: vec![],
        audience: AUD.into(),
        name_claim: "email".into(),
        groups_claim: String::new(),
        ca_pem: Some("not a certificate".into()),
        discovery_token_file: None,
    };
    assert!(Oidc::new(cfg).is_err());
}

/// #188: an issuer that counts discovery and JWKS requests, optionally failing
/// every one of them.
async fn start_counting_issuer(fail: bool) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    use axum::http::StatusCode;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (discovery, jwks) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (b, d, j) = (base.clone(), discovery.clone(), jwks.clone());
    let app = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let (b, d) = (b.clone(), d.clone());
                async move {
                    d.fetch_add(1, Ordering::SeqCst);
                    if fail {
                        return Err(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    Ok(Json(json!({"issuer": b, "jwks_uri": format!("{b}/jwks")})))
                }
            }),
        )
        .route(
            "/jwks",
            get(move || {
                let j = j.clone();
                async move {
                    j.fetch_add(1, Ordering::SeqCst);
                    Json(JwkSet {
                        keys: vec![rsa_key().1.clone()],
                    })
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, discovery, jwks)
}

fn counting_oidc(issuer: &str) -> Arc<Oidc> {
    Arc::new(
        Oidc::new(OidcConfig {
            issuers: vec![issuer.to_owned()],
            audience: AUD.into(),
            name_claim: "email".into(),
            groups_claim: String::new(),
            ca_pem: None,
            discovery_token_file: None,
        })
        .unwrap(),
    )
}

/// Validate `jwt` from `n` concurrent tasks; returns how many succeeded.
async fn validate_concurrently(oidc: &Arc<Oidc>, jwt: &str, n: usize) -> usize {
    let tasks: Vec<_> = (0..n)
        .map(|_| {
            let (oidc, jwt) = (oidc.clone(), jwt.to_owned());
            tokio::spawn(async move { oidc.validate(&jwt).await.is_ok() })
        })
        .collect();
    let mut ok = 0;
    for t in tasks {
        ok += usize::from(t.await.unwrap());
    }
    ok
}

/// #188: a burst of tokens naming an unknown `kid` (key rotation, or forged
/// tokens with a valid `iss`) refreshes the issuer's keys once, not once per
/// request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oidc_unknown_kid_burst_fetches_keys_once() {
    let (issuer, discovery, jwks) = start_counting_issuer(false).await;
    let oidc = counting_oidc(&issuer);
    let forged = token(&issuer, json!({}), Algorithm::RS256, "rotated-away");

    assert_eq!(validate_concurrently(&oidc, &forged, 50).await, 0);
    assert_eq!(validate_concurrently(&oidc, &forged, 50).await, 0);
    assert_eq!(discovery.load(Ordering::SeqCst), 1, "discovery fetches");
    assert_eq!(jwks.load(Ordering::SeqCst), 1, "JWKS fetches");

    // The one refresh loaded the issuer's real keys.
    let valid = token(
        &issuer,
        json!({"email": "a@example.com"}),
        Algorithm::RS256,
        "k1",
    );
    assert_eq!(validate_concurrently(&oidc, &valid, 20).await, 20);
    assert_eq!(jwks.load(Ordering::SeqCst), 1);
}

/// #188: a failing issuer is retried at most once per refresh interval, not on
/// every request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oidc_failing_issuer_is_not_hammered() {
    let (issuer, discovery, _) = start_counting_issuer(true).await;
    let oidc = counting_oidc(&issuer);
    let jwt = token(&issuer, json!({}), Algorithm::RS256, "k1");

    assert_eq!(validate_concurrently(&oidc, &jwt, 30).await, 0);
    for _ in 0..5 {
        assert!(oidc.validate(&jwt).await.is_err());
    }
    assert_eq!(discovery.load(Ordering::SeqCst), 1, "discovery fetches");
}

/// #188: a failed warm-up (the issuer was down at startup) doesn't count as a
/// refresh attempt: the first token that needs the keys still fetches them.
#[tokio::test]
async fn oidc_failed_warm_up_does_not_delay_the_first_refresh() {
    let (down, discovery, _) = start_counting_issuer(true).await;
    let oidc = counting_oidc(&down);
    assert!(oidc.warm_up().await.is_err());
    let jwt = token(&down, json!({}), Algorithm::RS256, "k1");
    assert!(oidc.validate(&jwt).await.is_err());
    assert_eq!(
        discovery.load(Ordering::SeqCst),
        2,
        "warm-up, then one refresh for the first token"
    );
}

/// #283: `validate_cached` (used for clients over their failure limit) never
/// asks the issuer. A token whose key isn't known yet is `None`, not an
/// error; once keys are fetched, valid tokens pass and bad ones fail.
#[tokio::test]
async fn oidc_validate_cached_never_fetches() {
    let (issuer, discovery, jwks) = start_counting_issuer(false).await;
    let oidc = counting_oidc(&issuer);
    let valid = token(
        &issuer,
        json!({"email": "a@example.com"}),
        Algorithm::RS256,
        "k1",
    );
    assert_eq!(oidc.validate_cached(&valid).await, Ok(None));
    assert_eq!(discovery.load(Ordering::SeqCst), 0, "no fetch");

    oidc.validate(&valid).await.unwrap();
    assert_eq!(jwks.load(Ordering::SeqCst), 1);
    let id = oidc.validate_cached(&valid).await.unwrap().unwrap();
    assert_eq!(id.name, "a@example.com");
    let other_kid = token(&issuer, json!({}), Algorithm::RS256, "k2");
    assert_eq!(oidc.validate_cached(&other_kid).await, Ok(None));
    let wrong_aud = token(
        &issuer,
        json!({"aud": "someone-else"}),
        Algorithm::RS256,
        "k1",
    );
    assert!(oidc.validate_cached(&wrong_aud).await.is_err());
    assert_eq!(jwks.load(Ordering::SeqCst), 1, "still one fetch");
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[derive(Debug)]
struct CountingStore {
    inner: Arc<dyn ObjectStore>,
    usage_puts: AtomicUsize,
}

impl std::fmt::Display for CountingStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CountingStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for CountingStore {
    async fn put_opts(
        &self,
        location: &object_store::path::Path,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        if location.as_ref().contains("/key-usage/") {
            self.usage_puts.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.put_opts(location, payload, opts).await
    }
    async fn put_multipart_opts(
        &self,
        location: &object_store::path::Path,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }
    async fn get_opts(
        &self,
        location: &object_store::path::Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        self.inner.get_opts(location, options).await
    }
    fn delete_stream(
        &self,
        locations: futures::stream::BoxStream<
            'static,
            object_store::Result<object_store::path::Path>,
        >,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::path::Path>> {
        self.inner.delete_stream(locations)
    }
    fn list(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &object_store::path::Path,
        to: &object_store::path::Path,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

#[tokio::test]
async fn key_expiry_validation_and_immediate_cutoff() {
    use reqwest::Method as M;
    let e = Env::new().await;
    let admin = basic(ADMIN_ID, ADMIN_SECRET);

    // Bootstrap admin key never expires.
    let (st, adm_info) = e
        .call(M::GET, "/api/v1/principals/admin", Some(&admin), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(adm_info["keys"][0]["expires_ms"].is_null());

    // Create a non-admin principal.
    assert_eq!(
        e.call(
            M::POST,
            "/api/v1/principals",
            Some(&admin),
            Some(json!({"name": "rotator"})),
        )
        .await
        .0,
        StatusCode::CREATED
    );

    // Empty body and literal JSON `null` both create a non-expiring key.
    let (st, no_exp) = e
        .call(
            M::POST,
            "/api/v1/principals/rotator/keys",
            Some(&admin),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(no_exp["expires_ms"].is_null());
    let (st, null_exp) = e
        .call(
            M::POST,
            "/api/v1/principals/rotator/keys",
            Some(&admin),
            Some(Value::Null),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(null_exp["expires_ms"].is_null());

    // Invalid expiry payloads are rejected with 422.
    let past = unix_ms() - 60_000;
    for bad in [
        json!({"expires_ms": past}),
        json!({"expires_in_seconds": 0}),
        json!({"expires_ms": unix_ms() + 60_000, "expires_in_seconds": 60}),
        json!({"unknown_field": 1}),
    ] {
        let (st, _) = e
            .call(
                M::POST,
                "/api/v1/principals/rotator/keys",
                Some(&admin),
                Some(bad.clone()),
            )
            .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }

    // Key with absolute expires_ms works, then stops IMMEDIATELY at expiry
    // even while cached in KeyCache (well within the 60s cache TTL).
    let target_exp = unix_ms() + 1_500;
    let (st, short) = e
        .call(
            M::POST,
            "/api/v1/principals/rotator/keys",
            Some(&admin),
            Some(json!({"expires_ms": target_exp})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(short["expires_ms"].as_i64(), Some(target_exp));
    let short_auth = basic(
        short["access_key_id"].as_str().unwrap(),
        short["secret"].as_str().unwrap(),
    );
    assert_eq!(
        e.call(M::GET, "/api/v1/whoami", Some(&short_auth), None)
            .await
            .0,
        StatusCode::OK
    );

    // Wait past expiry (far less than KEY_CACHE_TTL = 60s).
    let remaining = (target_exp - unix_ms() + 50).max(0);
    tokio::time::sleep(std::time::Duration::from_millis(
        u64::try_from(remaining).unwrap_or(0),
    ))
    .await;
    let (st, problem) = e
        .call(M::GET, "/api/v1/whoami", Some(&short_auth), None)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(problem["detail"], "invalid access key");

    // Also test expires_in_seconds.
    let (st, rel) = e
        .call(
            M::POST,
            "/api/v1/principals/rotator/keys",
            Some(&admin),
            Some(json!({"expires_in_seconds": 3600})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(rel["expires_ms"].as_i64().unwrap() > unix_ms() + 3_500_000);
}

#[tokio::test]
async fn last_used_is_throttled_degrades_on_corrupt_and_cleans_up() {
    use object_store::ObjectStoreExt;
    let raw: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let store = Arc::new(CountingStore {
        inner: raw.clone(),
        usage_puts: AtomicUsize::new(0),
    });
    let principals = PrincipalStore::new(store.clone(), "lake");
    principals.create("svc", false).await.unwrap();
    let k = principals.create_key("svc").await.unwrap();
    assert_eq!(principals.last_used(&k.access_key_id).await.unwrap(), None);

    let auth = Authenticator::new(principals.clone(), None, HashSet::new())
        .with_last_used_interval(std::time::Duration::from_millis(500));
    let hdr = basic(&k.access_key_id, &k.secret);

    // Multiple requests within the interval write usage only once.
    for _ in 0..5 {
        auth.authenticate(Some(&hdr)).await.unwrap();
    }
    assert_eq!(store.usage_puts.load(Ordering::SeqCst), 1);
    let first = principals
        .last_used(&k.access_key_id)
        .await
        .unwrap()
        .expect("usage recorded");

    // After the interval elapses, usage is written again.
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    auth.authenticate(Some(&hdr)).await.unwrap();
    assert_eq!(store.usage_puts.load(Ordering::SeqCst), 2);
    let second = principals
        .last_used(&k.access_key_id)
        .await
        .unwrap()
        .unwrap();
    assert!(second >= first);

    // Corrupt usage record degrades cleanly to None without breaking auth.
    let usage_path =
        object_store::path::Path::from(format!("lake/_ledge-server/key-usage/{}", k.access_key_id));
    raw.put(&usage_path, object_store::PutPayload::from("not json"))
        .await
        .unwrap();
    assert_eq!(principals.last_used(&k.access_key_id).await.unwrap(), None);
    assert!(principals.last_used_map().await.unwrap().is_empty());
    assert!(auth.authenticate(Some(&hdr)).await.is_ok());

    // Revoking the key deletes its usage object.
    raw.put(
        &usage_path,
        object_store::PutPayload::from(r#"{"last_used_ms":123}"#),
    )
    .await
    .unwrap();
    principals
        .delete_key("svc", &k.access_key_id)
        .await
        .unwrap();
    assert!(raw.get(&usage_path).await.is_err());

    // Deleting a principal deletes usage objects of its keys too.
    let k2 = principals.create_key("svc").await.unwrap();
    principals
        .record_last_used(&k2.access_key_id, 456)
        .await
        .unwrap();
    let usage_path2 = object_store::path::Path::from(format!(
        "lake/_ledge-server/key-usage/{}",
        k2.access_key_id
    ));
    principals.delete("svc").await.unwrap();
    assert!(raw.get(&usage_path2).await.is_err());
}

#[tokio::test]
async fn list_keys_filters_stale_expiring_and_expired() {
    use object_store::ObjectStoreExt;
    use reqwest::Method as M;
    let e = Env::new().await;
    let admin = basic(ADMIN_ID, ADMIN_SECRET);
    let principals = PrincipalStore::new(e.store.clone(), "lake");
    principals.create("svc", false).await.unwrap();

    // Key 1: never used, old creation time -> stale for unused_for=30d
    let old_unused = principals.create_key("svc").await.unwrap();
    // Key 2: recently used -> not stale
    let recent_used = principals.create_key("svc").await.unwrap();
    // Key 3: expiring in 5 days -> matched by expiring_within=14d, not expired
    let soon_exp = unix_ms() + 5 * 86_400_000;
    let soon = principals
        .create_key_expiring("svc", Some(soon_exp))
        .await
        .unwrap();
    // Key 4: already expired -> matched by expired=true, NOT expiring_within=14d
    let expired_key = principals
        .create_key_expiring("svc", Some(unix_ms() + 60_000))
        .await
        .unwrap();

    // Age old_unused's created_ms to 40 days ago and expire expired_key in storage
    // (avoids sleeping for expiry in tests).
    let svc_path = object_store::path::Path::from("lake/_ledge-server/principals/svc.json");
    let raw_bytes = e.store.get(&svc_path).await.unwrap().bytes().await.unwrap();
    let mut svc_json: Value = serde_json::from_slice(&raw_bytes).unwrap();
    let forty_days_ago = unix_ms() - 40 * 86_400_000;
    let one_hour_ago = unix_ms() - 3_600_000;
    for k in svc_json["keys"].as_array_mut().unwrap() {
        if k["id"] == old_unused.access_key_id {
            k["created_ms"] = json!(forty_days_ago);
        }
        if k["id"] == expired_key.access_key_id {
            k["expires_ms"] = json!(one_hour_ago);
        }
    }
    e.store
        .put(
            &svc_path,
            object_store::PutPayload::from(serde_json::to_vec(&svc_json).unwrap()),
        )
        .await
        .unwrap();

    // Record recent usage for recent_used, soon, and expired_key.
    principals
        .record_last_used(&recent_used.access_key_id, unix_ms() - 3_600_000)
        .await
        .unwrap();
    principals
        .record_last_used(&soon.access_key_id, unix_ms() - 3_600_000)
        .await
        .unwrap();
    principals
        .record_last_used(&expired_key.access_key_id, unix_ms() - 3_600_000)
        .await
        .unwrap();

    let ids = |v: &Value| -> HashSet<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    };

    let (st, all) = e.call(M::GET, "/api/v1/keys", Some(&admin), None).await;
    assert_eq!(st, StatusCode::OK);
    let all_ids = ids(&all);
    assert!(all_ids.contains(ADMIN_ID));
    assert!(all_ids.contains(&old_unused.access_key_id));
    assert!(all_ids.contains(&recent_used.access_key_id));
    assert!(all_ids.contains(&soon.access_key_id));
    assert!(all_ids.contains(&expired_key.access_key_id));

    let (st, stale) = e
        .call(M::GET, "/api/v1/keys?unused_for=30d", Some(&admin), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        ids(&stale),
        HashSet::from([old_unused.access_key_id.clone()])
    );

    let (st, expiring) = e
        .call(
            M::GET,
            "/api/v1/keys?expiring_within=14d",
            Some(&admin),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ids(&expiring), HashSet::from([soon.access_key_id.clone()]));
    let soon_item = &expiring.as_array().unwrap()[0];
    assert_eq!(soon_item["principal"], "svc");
    assert_eq!(soon_item["expires_ms"].as_i64(), Some(soon_exp));
    assert!(soon_item["last_used_ms"].as_i64().is_some());

    let (st, exp_only) = e
        .call(M::GET, "/api/v1/keys?expired=true", Some(&admin), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        ids(&exp_only),
        HashSet::from([expired_key.access_key_id.clone()])
    );

    let (st, active) = e
        .call(M::GET, "/api/v1/keys?expired=false", Some(&admin), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!ids(&active).contains(&expired_key.access_key_id));
    assert!(ids(&active).contains(&soon.access_key_id));

    // Invalid duration query parameters return 422.
    for q in ["unused_for=0d", "unused_for=abc", "expiring_within=10y"] {
        let (st, _) = e
            .call(M::GET, &format!("/api/v1/keys?{q}"), Some(&admin), None)
            .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{q}");
    }
}
