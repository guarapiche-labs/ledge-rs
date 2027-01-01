//! Authorization (ADR 0008): every route, every role.
//!
//! For each role (none, reader, writer, maintainer, repository admin, global
//! admin) a fresh server is started and every route in the table is called.
//! A route the role may not use must answer with the authorization denial
//! (404 "repository …" without read access, 403 `forbidden` otherwise); a
//! route it may use must not. `every_route_is_covered` fails when a route is
//! added to `api.rs` without a row here.

use std::collections::HashSet;
use std::sync::Arc;

use base64::Engine;
use ledge_rs_core::{ObjectOptions, Repo};
use ledge_rs_server::access::{Role, Subject, SubjectKind};
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::{AppState, Catalog, router};
use object_store::ObjectStore;
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

const REPO: &str = "sec";

/// What a route needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Need {
    /// Any authenticated caller.
    Anyone,
    /// A role in the repository.
    Repo(Role),
    /// `admin` at global scope.
    GlobalAdmin,
}

/// The caller's grants in a test run.
#[derive(Clone, Copy, Debug)]
enum Caller {
    Nobody,
    In(Role),
    GlobalAdmin,
}

impl Caller {
    fn may(self, need: Need) -> bool {
        match (self, need) {
            (_, Need::Anyone) | (Caller::GlobalAdmin, _) => true,
            (Caller::In(have), Need::Repo(r)) => have >= r,
            _ => false,
        }
    }
    fn reads(self) -> bool {
        !matches!(self, Caller::Nobody)
    }
}

/// (method, route template as in `api.rs`, concrete path, body, need).
#[rustfmt::skip]
#[allow(clippy::too_many_lines)] // one row per route
fn table() -> Vec<(Method, &'static str, String, Option<Value>, Need)> {
    use Need::{Anyone, GlobalAdmin, Repo as R};
    use Role::{Admin, Maintainer, Reader, Writer};
    let r = |p: &str| format!("/api/v1/repos/{REPO}{p}");
    let a = |p: &str| format!("/api/v1{p}");
    vec![
        (Method::GET, "/whoami", a("/whoami"), None, Anyone),
        (Method::GET, "/signing-keys", a("/signing-keys"), None, Anyone),
        (Method::GET, "/audit", a("/audit"), None, GlobalAdmin),
        (Method::GET, "/principals", a("/principals"), None, GlobalAdmin),
        (Method::POST, "/principals", a("/principals"), Some(json!({"name": "new-one"})), GlobalAdmin),
        (Method::GET, "/principals/{name}", a("/principals/admin"), None, GlobalAdmin),
        (Method::DELETE, "/principals/{name}", a("/principals/nobody-here"), None, GlobalAdmin),
        (Method::POST, "/principals/{name}/keys", a("/principals/nobody-here/keys"), None, GlobalAdmin),
        (Method::DELETE, "/principals/{name}/keys/{id}", a("/principals/nobody-here/keys/LKNOSUCHKEY000000001"), None, GlobalAdmin),
        (Method::GET, "/access", a("/access"), None, GlobalAdmin),
        (Method::POST, "/access", a("/access"), Some(json!({"subject": {"kind": "user", "name": "x@y"}, "role": "reader", "scope": "*"})), GlobalAdmin),
        (Method::DELETE, "/access/{id}", a("/access/0000000000000000"), None, GlobalAdmin),
        // listing is filtered (see listing_and_creating_follow_scopes)
        (Method::GET, "/repos", a("/repos"), None, Anyone),
        // creating needs admin on a scope matching the name: only `*` matches `sec-two`
        (Method::POST, "/repos", a("/repos"), Some(json!({"name": "sec-two"})), GlobalAdmin),
        (Method::GET, "/repos/{repo}", r(""), None, R(Reader)),
        (Method::GET, "/repos/{repo}/settings", r("/settings"), None, R(Reader)),
        (Method::PUT, "/repos/{repo}/settings", r("/settings"), Some(json!({"protected_branches": ["main"]})), R(Admin)),
        (Method::GET, "/repos/{repo}/branches", r("/branches"), None, R(Reader)),
        (Method::POST, "/repos/{repo}/branches", r("/branches"), Some(json!({"name": "feature"})), R(Writer)),
        (Method::GET, "/repos/{repo}/branches/{branch}", r("/branches/dev"), None, R(Reader)),
        (Method::DELETE, "/repos/{repo}/branches/{branch}", r("/branches/dev"), None, R(Writer)),
        (Method::DELETE, "/repos/{repo}/branches/{branch}", r("/branches/main"), None, R(Maintainer)),
        (Method::PUT, "/repos/{repo}/branches/{branch}/objects/{*path}", r("/branches/dev/objects/y"), None, R(Writer)),
        (Method::PUT, "/repos/{repo}/branches/{branch}/objects/{*path}", r("/branches/main/objects/y"), None, R(Maintainer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/copy", r("/branches/dev/copy"), Some(json!({"from": "x", "to": "x2"})), R(Writer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/copy", r("/branches/main/copy"), Some(json!({"from": "x", "to": "x2", "source_ref": "dev"})), R(Maintainer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/move", r("/branches/dev/move"), Some(json!({"from": "x2", "to": "x3"})), R(Writer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/move", r("/branches/main/move"), Some(json!({"from": "x2", "to": "x3"})), R(Maintainer)),
        (Method::DELETE, "/repos/{repo}/branches/{branch}/objects", r("/branches/dev/objects?prefix=d"), None, R(Writer)),
        (Method::DELETE, "/repos/{repo}/branches/{branch}/objects", r("/branches/main/objects?prefix=d"), None, R(Maintainer)),
        (Method::DELETE, "/repos/{repo}/branches/{branch}/objects/{*path}", r("/branches/dev/objects/x"), None, R(Writer)),
        (Method::GET, "/repos/{repo}/branches/{branch}/status", r("/branches/dev/status"), None, R(Reader)),
        (Method::POST, "/repos/{repo}/branches/{branch}/commits", r("/branches/dev/commits"), Some(json!({"message": "m"})), R(Writer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/commits", r("/branches/main/commits"), Some(json!({"message": "m"})), R(Maintainer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/compact", r("/branches/dev/compact"), None, R(Writer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/compact", r("/branches/main/compact"), None, R(Maintainer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/merge", r("/branches/main/merge"), Some(json!({"source": "dev"})), R(Maintainer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/merge", r("/branches/dev/merge"), Some(json!({"source": "main"})), R(Writer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/reset", r("/branches/dev/reset"), Some(json!({})), R(Writer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/reset", r("/branches/main/reset"), Some(json!({"hard": "main"})), R(Maintainer)),
        (Method::POST, "/repos/{repo}/branches/{branch}/revert", r("/branches/dev/revert"), Some(json!({"commit": "dev"})), R(Writer)),
        (Method::GET, "/repos/{repo}/tags", r("/tags"), None, R(Reader)),
        (Method::POST, "/repos/{repo}/tags", r("/tags"), Some(json!({"name": "t2", "ref": "main"})), R(Writer)),
        (Method::DELETE, "/repos/{repo}/tags/{tag}", r("/tags/t1"), None, R(Maintainer)),
        (Method::GET, "/repos/{repo}/refs/{reference}", r("/refs/main"), None, R(Reader)),
        (Method::GET, "/repos/{repo}/refs/{reference}/log", r("/refs/main/log"), None, R(Reader)),
        (Method::GET, "/repos/{repo}/refs/{reference}/tree", r("/refs/dev/tree"), None, R(Reader)),
        (Method::GET, "/repos/{repo}/refs/{reference}/tree", r("/refs/dev/tree?delimiter=/"), None, R(Reader)),
        (Method::GET, "/repos/{repo}/refs/{reference}/verify", r("/refs/dev/verify"), None, R(Reader)),
        (Method::POST, "/repos/{repo}/refs/{reference}/locations", r("/refs/dev/locations"), Some(json!({"paths": ["x"]})), R(Reader)),
        (Method::GET, "/repos/{repo}/refs/{reference}/objects/{*path}", r("/refs/dev/objects/x"), None, R(Reader)),
        (Method::GET, "/repos/{repo}/refs/{reference}/stat/{*path}", r("/refs/dev/stat/x"), None, R(Reader)),
        (Method::GET, "/repos/{repo}/commits/{id}", r("/commits/main"), None, R(Reader)),
        (Method::GET, "/repos/{repo}/compare/{spec}", r("/compare/main...dev"), None, R(Reader)),
        (Method::GET, "/repos/{repo}/compare/{spec}/counts", r("/compare/main...dev/counts"), None, R(Reader)),
        (Method::POST, "/repos/{repo}/uploads", r("/uploads"), None, R(Writer)),
        (Method::POST, "/repos/{repo}/gc", r("/gc"), Some(json!({})), R(Admin)),
        (Method::POST, "/repos/{repo}/fsck", r("/fsck"), Some(json!({})), R(Admin)),
        // last: it deletes the repository
        (Method::DELETE, "/repos/{repo}", r(""), None, R(Admin)),
    ]
}

const ADMIN_ID: &str = "LKACCESSTESTADMIN001";
const ADMIN_SECRET: &str = "access-test-admin-secret";

fn basic(id: &str, secret: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"))
    )
}

/// A server with repository `sec` (main protected; branch `dev` with object `x`;
/// tag `t1`) and a caller with the given grants. Returns (base URL, caller auth).
async fn start(caller: Caller) -> (String, String) {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let principals = PrincipalStore::new(store.clone(), "lake");
    principals
        .bootstrap_admin("admin", ADMIN_ID, ADMIN_SECRET)
        .await
        .unwrap();
    principals
        .create("caller", matches!(caller, Caller::GlobalAdmin))
        .await
        .unwrap();
    let key = principals.create_key("caller").await.unwrap();
    let auth = Authenticator::new(principals, None, HashSet::new());
    if let Caller::In(role) = caller {
        // A binding on another repository must not leak into `sec`.
        let subject = Subject {
            kind: SubjectKind::Service,
            name: "caller".into(),
        };
        auth.access
            .grant(subject.clone(), Role::Admin, "other-*", "test")
            .await
            .unwrap();
        auth.access
            .grant(subject, role, REPO, "test")
            .await
            .unwrap();
    }
    let catalog = Catalog::new(store, "lake");
    let r = catalog.create(REPO, "main").await.unwrap();
    r.create_branch("dev", "main").await.unwrap();
    Repo::put(
        &r,
        "dev",
        "x",
        bytes::Bytes::from_static(b"1"),
        &ObjectOptions::default(),
    )
    .await
    .unwrap();
    Repo::commit(&r, "dev", "add x", std::collections::BTreeMap::new(), None)
        .await
        .unwrap();
    r.create_tag("t1", "main").await.unwrap();
    let state = Arc::new(AppState {
        catalog,
        auth: AuthMode::Enforced(Arc::new(auth)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    (
        format!("http://{addr}"),
        basic(&key.access_key_id, &key.secret),
    )
}

/// `Some(true)` for "denied by authorization", from the problem document.
fn denied(status: StatusCode, body: &Value) -> bool {
    let title = body["title"].as_str().unwrap_or("");
    let detail = body["detail"].as_str().unwrap_or("");
    (status == StatusCode::FORBIDDEN && title == "forbidden")
        || (status == StatusCode::NOT_FOUND && detail == format!("not found: repository {REPO}"))
}

async fn check(caller: Caller) {
    let (base, auth) = start(caller).await;
    let http = Client::new();
    for (method, template, path, body, need) in table() {
        let mut req = http
            .request(method.clone(), format!("{base}{path}"))
            .header("authorization", &auth);
        req = match body {
            Some(b) => req.json(&b),
            None => req.body("data"),
        };
        let resp = req.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let what = format!("{caller:?} {method} {template} ({path}): {status} {text}");
        if caller.may(need) {
            assert!(!denied(status, &body), "should be allowed: {what}");
        } else {
            assert!(denied(status, &body), "should be denied: {what}");
            if let Need::Repo(_) = need {
                let expected = if caller.reads() {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::NOT_FOUND // no read access: the repository is hidden
                };
                assert_eq!(status, expected, "{what}");
            }
        }
    }
}

#[tokio::test]
async fn no_role() {
    check(Caller::Nobody).await;
}

#[tokio::test]
async fn reader() {
    check(Caller::In(Role::Reader)).await;
}

#[tokio::test]
async fn writer() {
    check(Caller::In(Role::Writer)).await;
}

#[tokio::test]
async fn maintainer() {
    check(Caller::In(Role::Maintainer)).await;
}

#[tokio::test]
async fn repository_admin() {
    check(Caller::In(Role::Admin)).await;
}

#[tokio::test]
async fn global_admin() {
    check(Caller::GlobalAdmin).await;
}

#[tokio::test]
async fn listing_and_creating_follow_scopes() {
    let (base, auth) = start(Caller::In(Role::Reader)).await;
    let http = Client::new();
    let admin = basic(ADMIN_ID, ADMIN_SECRET);
    // another repository the caller can't see
    let st = http
        .post(format!("{base}/api/v1/repos"))
        .header("authorization", &admin)
        .json(&json!({"name": "hidden"}))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(st, StatusCode::CREATED);
    let listed: Value = http
        .get(format!("{base}/api/v1/repos"))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed, json!([REPO]));
    // admin on `other-*` lets the caller create matching repositories only
    for (name, expected) in [
        ("other-team", StatusCode::CREATED),
        ("elsewhere", StatusCode::FORBIDDEN),
    ] {
        let st = http
            .post(format!("{base}/api/v1/repos"))
            .header("authorization", &auth)
            .json(&json!({"name": name}))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(st, expected, "{name}");
    }
    // whoami shows the effective bindings
    let me: Value = http
        .get(format!("{base}/api/v1/whoami"))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        me["roles"],
        json!([{"scope": "other-*", "role": "admin"}, {"scope": REPO, "role": "reader"}])
    );
}

/// Every `.route("…")` in `api.rs` has at least one row in the table.
#[test]
fn every_route_is_covered() {
    let src = include_str!("../src/api.rs");
    let covered: HashSet<&str> = table().iter().map(|(_, t, ..)| *t).collect();
    let mut routes = Vec::new();
    for chunk in src.split(".route(").skip(1) {
        let path = chunk.trim_start().trim_start_matches('"');
        let path = &path[..path.find('"').unwrap()];
        routes.push(path.to_owned());
    }
    let api: Vec<&String> = routes
        .iter()
        .filter(|r| !["/healthz", "/readyz", "/openapi.json"].contains(&r.as_str()))
        .collect();
    assert!(api.len() >= 25, "parsed too few routes: {api:?}");
    for r in api {
        assert!(
            covered.contains(r.as_str()),
            "route {r} has no row in the access table"
        );
    }
}
