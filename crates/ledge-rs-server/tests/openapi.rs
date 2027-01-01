//! The `OpenAPI` document (#19): it matches the committed snapshot, covers every
//! route, is served without credentials, and its response types match what
//! the server actually returns.
//!
//! Regenerate the snapshot after an API change:
//! `LEDGE_UPDATE_OPENAPI=1 cargo test -p ledge-rs-server --test openapi`

use std::collections::HashSet;
use std::sync::Arc;

use base64::Engine;
use ledge_rs_server::access::Binding;
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::openapi::{
    AuditLogPage, BranchInfo, Change, ChangePage, Commit, CompareCounts, Count, FsckReport,
    GcReport, LocationsResponse, LogPage, NamedRef, NewKey, PathEntry, PrincipalInfo,
    PrincipalKeyInfo, Problem, RepoInfo, ResetResult, ResolvedRef, Settings, SignatureReport,
    SigningKeys, TreePage, Uploaded, Whoami,
};
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::{AppState, Catalog, router};
use object_store::ObjectStore;
use reqwest::{Client, Method, Method as M, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const SNAPSHOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/api/openapi.json");

#[test]
fn snapshot_is_current() {
    let generated = ledge_rs_server::openapi::json() + "\n";
    if std::env::var_os("LEDGE_UPDATE_OPENAPI").is_some() {
        std::fs::create_dir_all(std::path::Path::new(SNAPSHOT).parent().unwrap()).unwrap();
        std::fs::write(SNAPSHOT, &generated).unwrap();
    }
    let committed = std::fs::read_to_string(SNAPSHOT).unwrap_or_default();
    assert!(
        committed == generated,
        "docs/api/openapi.json is stale: run `LEDGE_UPDATE_OPENAPI=1 cargo test -p ledge-rs-server --test openapi` and commit it"
    );
}

/// (method, path) of every route in `api.rs`, as the document spells them.
fn routes() -> Vec<(String, String)> {
    let src = include_str!("../src/api.rs");
    let mut out = Vec::new();
    for chunk in src.split(".route(").skip(1) {
        let chunk = chunk.split(".route(").next().unwrap();
        let path = chunk.trim_start().trim_start_matches('"');
        let path = &path[..path.find('"').unwrap()];
        if ["/healthz", "/readyz", "/openapi.json"].contains(&path) {
            continue;
        }
        let path = format!("/api/v1{}", path.replace("{*path}", "{path}"));
        let call_end = chunk.find("))").map_or(chunk.len(), |i| i + 2);
        for m in ["get", "post", "put", "delete"] {
            for prefix in [" ", "(", "."] {
                if chunk[..call_end].contains(&format!("{prefix}{m}(")) {
                    out.push((m.to_owned(), path.clone()));
                    break;
                }
            }
        }
    }
    out
}

#[test]
fn every_route_is_documented() {
    let doc: Value = serde_json::from_str(&ledge_rs_server::openapi::json()).unwrap();
    let routes = routes();
    assert!(routes.len() >= 39, "parsed too few routes: {routes:?}");
    let mut documented = HashSet::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        for m in item.as_object().unwrap().keys() {
            documented.insert((m.clone(), path.clone()));
        }
    }
    for r in &routes {
        assert!(
            documented.contains(r),
            "route {} {} is not in the OpenAPI document",
            r.0,
            r.1
        );
    }
    assert_eq!(
        documented.len(),
        routes.len(),
        "documented operations without a route"
    );
    // every operation references the problem+json errors
    for (path, item) in doc["paths"].as_object().unwrap() {
        for (m, op) in item.as_object().unwrap() {
            let r = op["responses"]["404"]["$ref"].as_str().unwrap_or_default();
            assert_eq!(r, "#/components/responses/NotFound", "{m} {path}");
        }
    }
}

struct Server {
    base: String,
    http: Client,
    auth: Option<String>,
}

impl Server {
    async fn start(auth_on: bool) -> Self {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let (auth, header) = if auth_on {
            let principals = PrincipalStore::new(store.clone(), "lake");
            principals
                .bootstrap_admin("admin", "LKOPENAPITESTADMIN01", "openapi-test-admin-secret")
                .await
                .unwrap();
            let header = format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD
                    .encode("LKOPENAPITESTADMIN01:openapi-test-admin-secret")
            );
            (
                AuthMode::Enforced(Arc::new(Authenticator::new(
                    principals,
                    None,
                    HashSet::new(),
                ))),
                Some(header),
            )
        } else {
            (AuthMode::None, None)
        };
        let state = Arc::new(AppState {
            // signed, so documented commit shapes include the signature
            catalog: Catalog::new(store, "lake").with_signing(
                Some(Arc::new(ledge_rs_core::SigningKey::from_seed(&[9; 32]))),
                None,
            ),
            auth,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
        Self {
            base: format!("http://{addr}/api/v1"),
            http: Client::new(),
            auth: header,
        }
    }

    /// Call and deserialize into the documented type, which rejects unknown fields.
    async fn call<T: DeserializeOwned>(&self, m: Method, path: &str, body: Option<Value>) -> T {
        let mut req = self.http.request(m.clone(), format!("{}{path}", self.base));
        if let Some(a) = &self.auth {
            req = req.header("authorization", a);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        serde_json::from_str(&text).unwrap_or_else(|e| {
            panic!("{m} {path} ({status}) does not match its schema: {e}\n{text}")
        })
    }

    async fn put_bytes<T: DeserializeOwned>(&self, path: &str, bytes: &'static [u8]) -> T {
        let mut req = self
            .http
            .request(
                if path.contains("/uploads") {
                    Method::POST
                } else {
                    Method::PUT
                },
                format!("{}{path}", self.base),
            )
            .header("x-ledge-meta-source", "test")
            .body(bytes);
        if let Some(a) = &self.auth {
            req = req.header("authorization", a);
        }
        let text = req.send().await.unwrap().text().await.unwrap();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}\n{text}"))
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one call per operation
async fn responses_match_the_documented_types() {
    let s = Server::start(false).await;
    let _: Whoami = s.call(M::GET, "/whoami", None).await;
    let _: RepoInfo = s
        .call(M::POST, "/repos", Some(json!({"name": "docs"})))
        .await;
    let _: RepoInfo = s.call(M::GET, "/repos/docs", None).await;
    let _: Vec<String> = s.call(M::GET, "/repos", None).await;
    let _: Settings = s.call(M::GET, "/repos/docs/settings", None).await;
    let _: Settings = s
        .call(
            M::PUT,
            "/repos/docs/settings",
            Some(json!({"protected_branches": ["main"]})),
        )
        .await;
    let _: NamedRef = s
        .call(
            M::POST,
            "/repos/docs/branches",
            Some(json!({"name": "dev"})),
        )
        .await;
    let _: Vec<NamedRef> = s.call(M::GET, "/repos/docs/branches", None).await;
    let _: BranchInfo = s.call(M::GET, "/repos/docs/branches/dev", None).await;
    let _: PathEntry = s
        .put_bytes("/repos/docs/branches/dev/objects/a/b.csv", b"x,y\n1,2\n")
        .await;
    let _: Vec<Change> = s
        .call(M::GET, "/repos/docs/branches/dev/status", None)
        .await;
    let c: Commit = s
        .call(
            M::POST,
            "/repos/docs/branches/dev/commits",
            Some(json!({"message": "m", "metadata": {"k": "v"}})),
        )
        .await;
    let up: Uploaded = s.put_bytes("/repos/docs/uploads", b"direct").await;
    let _: Commit = s
        .call(
            M::POST,
            "/repos/docs/branches/dev/commits",
            Some(json!({"message": "direct", "changes": {"c.txt": serde_json::to_value(up_entry(&up)).unwrap(), "a/b.csv": null}})),
        )
        .await;
    let _: Commit = s
        .call(
            M::POST,
            "/repos/docs/branches/dev/revert",
            Some(json!({"commit": "dev"})),
        )
        .await;
    let _: Commit = s
        .call(
            M::POST,
            "/repos/docs/branches/main/merge",
            Some(json!({"source": "dev"})),
        )
        .await;
    let _: NamedRef = s
        .call(
            M::POST,
            "/repos/docs/tags",
            Some(json!({"name": "v1", "ref": "main"})),
        )
        .await;
    let _: Vec<NamedRef> = s.call(M::GET, "/repos/docs/tags", None).await;
    let _: ResolvedRef = s.call(M::GET, "/repos/docs/refs/main", None).await;
    let _: LogPage = s
        .call(M::GET, "/repos/docs/refs/main/log?limit=1", None)
        .await;
    let _: TreePage = s.call(M::GET, "/repos/docs/refs/dev~2/tree", None).await;
    let dir: TreePage = s
        .call(M::GET, "/repos/docs/refs/dev~2/tree?delimiter=/", None)
        .await;
    assert_eq!(dir.prefixes, ["a/"]);
    let copied: Count = s
        .call(
            M::POST,
            "/repos/docs/branches/dev/copy",
            Some(json!({"from": "a", "to": "z", "source_ref": "dev~2", "recursive": true})),
        )
        .await;
    assert_eq!(copied.count, 1);
    let _: Count = s
        .call(
            M::POST,
            "/repos/docs/branches/dev/move",
            Some(json!({"from": "z", "to": "y", "recursive": true})),
        )
        .await;
    let _: Count = s
        .call(M::DELETE, "/repos/docs/branches/dev/objects?prefix=y", None)
        .await;
    let keys: SigningKeys = s.call(M::GET, "/signing-keys", None).await;
    assert_eq!(keys.trusted.len(), 1);
    assert_eq!(
        keys.signing_key.as_deref(),
        Some(keys.trusted[0].key.as_str())
    );
    let rep: SignatureReport = s.call(M::GET, "/repos/docs/refs/main/verify", None).await;
    assert!(rep.problems.is_empty() && rep.verified == rep.commits && rep.commits > 0);
    let _: PathEntry = s
        .call(M::GET, "/repos/docs/refs/dev~2/stat/a/b.csv", None)
        .await;
    let _: Commit = s
        .call(
            M::GET,
            &format!("/repos/docs/commits/{}", &c.id[..12]),
            None,
        )
        .await;
    let _: Vec<Change> = s.call(M::GET, "/repos/docs/compare/v1...dev~2", None).await;
    let _: ChangePage = s
        .call(M::GET, "/repos/docs/compare/v1...dev~2?limit=1", None)
        .await;
    let counts: CompareCounts = s
        .call(
            M::GET,
            "/repos/docs/compare/dev...dev~2/counts?limit=1",
            None,
        )
        .await;
    assert!(counts.capped && counts.merge_base.is_some(), "{counts:?}");
    let _: ResetResult = s
        .call(M::POST, "/repos/docs/branches/dev/reset", Some(json!({})))
        .await;
    let hard: ResetResult = s
        .call(
            M::POST,
            "/repos/docs/branches/dev/reset",
            Some(json!({"hard": "main"})),
        )
        .await;
    assert!(hard.commit.is_some());
    let _: GcReport = s.call(M::POST, "/repos/docs/gc", Some(json!({}))).await;
    let check: FsckReport = s
        .call(
            M::POST,
            "/repos/docs/fsck",
            Some(json!({"verify_data": "sample", "sample_rate": 0.5})),
        )
        .await;
    assert!(check.problems.is_empty());
    let p: Problem = s.call(M::GET, "/repos/nope", None).await;
    assert_eq!(p.status, 404);
    let p: Problem = s
        .call(
            M::POST,
            "/repos/docs/branches/main/commits",
            Some(json!({"message": "m"})),
        )
        .await;
    assert_eq!(p.status, 403);
    // In-memory store cannot sign: 409 direct-reads-unavailable matches Problem schema.
    let p: Problem = s
        .call(
            M::POST,
            "/repos/docs/refs/main/locations",
            Some(json!({"paths": ["a.txt"]})),
        )
        .await;
    assert_eq!(p.status, 409);
    // Ensure LocationsResponse deserializes strictly (`deny_unknown_fields`).
    let _: LocationsResponse = serde_json::from_value(json!({
        "commit": "00".repeat(32),
        "expires_at": null,
        "files": [{"path": "a.txt", "size": 1, "checksum": "11".repeat(32), "url": "s3://b/k"}],
        "missing": [],
    }))
    .unwrap();
}

fn up_entry(u: &Uploaded) -> Value {
    let e = &u.entry;
    json!({
        "address": e.address, "size": e.size, "checksum": e.checksum,
        "content_type": e.content_type, "mtime_ms": e.mtime_ms, "metadata": e.metadata,
    })
}

#[tokio::test]
async fn admin_responses_match_and_the_document_is_public() {
    let s = Server::start(true).await;
    let _: PrincipalInfo = s
        .call(M::POST, "/principals", Some(json!({"name": "ci"})))
        .await;
    let _: NewKey = s.call(M::POST, "/principals/ci/keys", None).await;
    let expiring: NewKey = s
        .call(
            M::POST,
            "/principals/ci/keys",
            Some(json!({"expires_in_seconds": 3600})),
        )
        .await;
    assert!(expiring.expires_ms.is_some());
    let _: Vec<PrincipalInfo> = s.call(M::GET, "/principals", None).await;
    let _: PrincipalInfo = s.call(M::GET, "/principals/ci", None).await;
    let all_keys: Vec<PrincipalKeyInfo> = s.call(M::GET, "/keys", None).await;
    assert!(all_keys.len() >= 2);
    let _: Binding = s
        .call(
            M::POST,
            "/access",
            Some(json!({"subject": {"kind": "service", "name": "ci"}, "role": "reader"})),
        )
        .await;
    let _: Vec<Binding> = s.call(M::GET, "/access", None).await;
    let _: AuditLogPage = s.call(M::GET, "/audit", None).await;
    let _: Whoami = s.call(M::GET, "/whoami", None).await;

    // no credentials needed for the document; the API itself still needs them
    let resp = s
        .http
        .get(format!("{}/openapi.json", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.text().await.unwrap(), ledge_rs_server::openapi::json());
    let resp = s
        .http
        .get(format!("{}/repos", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}
