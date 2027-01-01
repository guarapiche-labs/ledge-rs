//! HTTP endpoint and automatic background staging compaction (design 0026, #39).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use ledge_rs_server::audit::Audit;
use ledge_rs_server::compaction::AutoCompactor;
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::limits::BodyLimits;
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::{AppState, Catalog, router_with_compaction};
use object_store::ObjectStore;
use object_store::memory::InMemory;
use reqwest::{Client, StatusCode};
use serde_json::json;

const ADMIN_ID: &str = "LKCOMPACTADMIN000001";
const ADMIN_SECRET: &str = "compact-admin-secret-only-for-test";

fn basic(id: &str, secret: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"))
    )
}

async fn start_server(auth: bool, compact_after: usize) -> (String, Arc<AppState>, Option<String>) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut reader_auth = None;
    let auth_mode = if auth {
        let principals = PrincipalStore::new(store.clone(), "lake");
        principals
            .bootstrap_admin("admin", ADMIN_ID, ADMIN_SECRET)
            .await
            .unwrap();
        principals.create("reader", false).await.unwrap();
        let key = principals.create_key("reader").await.unwrap();
        reader_auth = Some(basic(&key.access_key_id, &key.secret));
        let authenticator = Authenticator::new(principals, None, HashSet::new());
        authenticator
            .access
            .grant(
                ledge_rs_server::access::Subject {
                    kind: ledge_rs_server::access::SubjectKind::Service,
                    name: "reader".into(),
                },
                ledge_rs_server::access::Role::Reader,
                "*",
                "admin",
            )
            .await
            .unwrap();
        AuthMode::Enforced(Arc::new(authenticator))
    } else {
        AuthMode::None
    };

    let state = Arc::new(AppState {
        catalog: Catalog::new(store, "lake"),
        auth: auth_mode,
    });
    let app = router_with_compaction(
        state.clone(),
        Arc::new(Audit::default()),
        BodyLimits::default(),
        None,
        Arc::new(ledge_rs_server::direct_reads::DirectReads::default()),
        Arc::new(AutoCompactor::new(compact_after)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/api/v1"), state, reader_auth)
}

#[tokio::test]
async fn compact_route_requires_writer_and_compacts_branch() {
    let (base, state, reader_auth) = start_server(true, 0).await;
    let http = Client::new();
    let admin = basic(ADMIN_ID, ADMIN_SECRET);
    let reader = reader_auth.unwrap();

    assert_eq!(
        http.post(format!("{base}/repos"))
            .header("authorization", &admin)
            .json(&json!({"name": "demo"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        http.post(format!("{base}/repos/demo/branches"))
            .header("authorization", &admin)
            .json(&json!({"name": "dev"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        http.put(format!("{base}/repos/demo/branches/dev/objects/a.txt"))
            .header("authorization", &admin)
            .body("hello")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CREATED
    );

    // Reader is forbidden.
    assert_eq!(
        http.post(format!("{base}/repos/demo/branches/dev/compact"))
            .header("authorization", &reader)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Admin (writer+) succeeds and marks the sealed token compacted.
    assert_eq!(
        http.post(format!("{base}/repos/demo/branches/dev/compact"))
            .header("authorization", &admin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let repo = state.catalog.get("demo").await.unwrap();
    assert_eq!(repo.branch_state("dev").await.unwrap().compacted.len(), 1);
}

#[tokio::test]
async fn automatic_background_compaction_triggers_after_threshold() {
    let (base, state, _) = start_server(false, 5).await;
    let http = Client::new();

    http.post(format!("{base}/repos"))
        .json(&json!({"name": "auto"}))
        .send()
        .await
        .unwrap();
    http.post(format!("{base}/repos/auto/branches"))
        .json(&json!({"name": "dev"}))
        .send()
        .await
        .unwrap();

    for i in 0..5 {
        assert_eq!(
            http.put(format!("{base}/repos/auto/branches/dev/objects/f-{i}.txt"))
                .body(format!("v{i}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CREATED
        );
    }

    let repo = state.catalog.get("auto").await.unwrap();
    let mut compacted = false;
    for _ in 0..50 {
        if !repo.branch_state("dev").await.unwrap().compacted.is_empty() {
            compacted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        compacted,
        "expected background compaction to run after 5 writes"
    );
}
