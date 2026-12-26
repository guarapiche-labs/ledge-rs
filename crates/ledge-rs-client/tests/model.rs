//! The HTTP client and `ledge-server` against a plain model: the same random
//! operations and checks as core's `model.rs`, over the network.

#[path = "../../ledge-rs-core/tests/model_suite/mod.rs"]
mod model_suite;

use std::sync::Arc;

use ledge_rs_client::{Client, Credentials};
use ledge_rs_core::Repo;
use ledge_rs_server::identity::AuthMode;
use ledge_rs_server::{AppState, Catalog, router};
use object_store::memory::InMemory;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_agrees_with_a_plain_model() {
    let state = Arc::new(AppState {
        catalog: Catalog::new(Arc::new(InMemory::new()), "lake"),
        auth: AuthMode::None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    let client = Client::new(&url, Credentials::None).unwrap();
    let runs = model_suite::seeds(12).map(|seed| {
        let client = client.clone();
        tokio::spawn(async move {
            let name = format!("model-{seed}");
            let r = client.create_repo(&name, "main").await.unwrap();
            r.set_protected_branches(vec![]).await.unwrap();
            model_suite::run(Arc::new(r), seed, 60).await;
        })
    });
    for run in futures::future::join_all(runs).await {
        run.unwrap();
    }
}
