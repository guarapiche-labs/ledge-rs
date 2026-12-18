//! Signed commits through the server (ADR 0009): everything the API commits
//! is signed; a commit planted directly in storage is reported by `verify`.

use std::sync::Arc;

use ledge_rs_core::{Commit, CommitId, SigningKey, TrustedKeys};
use ledge_rs_server::identity::AuthMode;
use ledge_rs_server::{AppState, Catalog, router};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use reqwest::{Client, Method};
use serde_json::{Value, json};

async fn start(catalog: Catalog) -> String {
    let state = Arc::new(AppState {
        catalog,
        auth: AuthMode::None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    format!("http://{addr}/api/v1")
}

async fn call(base: &str, m: Method, path: &str, body: Option<Value>) -> Value {
    let mut req = Client::new().request(m, format!("{base}{path}"));
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert!(status.is_success(), "{path}: {status} {text}");
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

/// Write `c` straight to storage and point `main` at it, as someone with
/// bucket access could. Returns its id.
async fn plant(
    store: &Arc<dyn ObjectStore>,
    repo: &ledge_rs_core::Repository,
    c: &Commit,
) -> String {
    let bytes = serde_json::to_vec(c).unwrap();
    let hex = CommitId::of(&bytes).to_string();
    store
        .put(
            &Path::from(format!(
                "lake/repos/sales/_ledge/commits/{}/{hex}",
                &hex[..2]
            )),
            PutPayload::from(bytes),
        )
        .await
        .unwrap();
    let mut state = repo.branch_state("main").await.unwrap();
    state.commit = hex.parse().unwrap();
    state.seq += 1;
    store
        .put(
            &Path::from("lake/repos/sales/_ledge/refs/branches/main"),
            PutPayload::from(serde_json::to_vec(&state).unwrap()),
        )
        .await
        .unwrap();
    hex
}

#[tokio::test]
async fn api_commits_are_signed_and_forgeries_reported() {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let key = Arc::new(SigningKey::from_seed(&[11; 32]));
    let old = SigningKey::from_seed(&[12; 32]); // a rotated-out key, still trusted
    let catalog = Catalog::new(store.clone(), "lake").with_signing(
        Some(key.clone()),
        Some(Arc::new(TrustedKeys::new([old.public()]))),
    );
    let base = start(catalog).await;

    let keys = call(&base, Method::GET, "/signing-keys", None).await;
    assert_eq!(keys["signing_key"], key.id());
    assert_eq!(keys["trusted"].as_array().unwrap().len(), 2);

    call(
        &base,
        Method::POST,
        "/repos",
        Some(json!({"name": "sales"})),
    )
    .await;
    call(
        &base,
        Method::POST,
        "/repos/sales/branches",
        Some(json!({"name": "dev"})),
    )
    .await;
    let put = Client::new()
        .put(format!("{base}/repos/sales/branches/dev/objects/a.csv"))
        .body("x\n")
        .send()
        .await
        .unwrap();
    assert!(put.status().is_success());
    call(
        &base,
        Method::POST,
        "/repos/sales/branches/dev/commits",
        Some(json!({"message": "load"})),
    )
    .await;
    call(
        &base,
        Method::POST,
        "/repos/sales/branches/main/merge",
        Some(json!({"source": "dev"})),
    )
    .await;
    let head = call(
        &base,
        Method::GET,
        "/repos/sales/refs/main/log?limit=1",
        None,
    )
    .await;
    assert_eq!(head["commits"][0]["signature"]["key"], key.id());
    let rep = call(&base, Method::GET, "/repos/sales/refs/main/verify", None).await;
    assert_eq!(rep["problems"], json!([]));
    assert_eq!(rep["verified"], rep["commits"]);

    // Someone with bucket access plants a commit on main.
    let id: CommitId = head["commits"][0]["id"].as_str().unwrap().parse().unwrap();
    let repo = ledge_rs_core::Repository::open(
        store.clone(),
        "lake/repos/sales",
        ledge_rs_core::RepoOptions::default(),
    )
    .await
    .unwrap();
    let base_commit = repo.commit_info(id).await.unwrap();
    let forged = Commit {
        parents: vec![id],
        generation: base_commit.generation + 1,
        author: Some("someone-else".into()),
        signature: None,
        ..base_commit
    };
    let hex = plant(&store, &repo, &forged).await;
    let rep = call(&base, Method::GET, "/repos/sales/refs/main/verify", None).await;
    assert_eq!(
        rep["problems"],
        json!([{"commit": hex, "kind": "commit-unsigned", "detail": "unsigned, but descends from a signed commit"}])
    );
}
