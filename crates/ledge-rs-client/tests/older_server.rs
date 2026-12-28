//! This client with a server from before 0.2.0, whose `compare` knows no
//! pages: it ignores `limit` and `after`, and sends every change (design 0023).

use axum::routing::get;
use futures::TryStreamExt;
use ledge_rs_client::{Client, Credentials};
use ledge_rs_core::{Repo, diff_stream};
use serde_json::json;

async fn server(changes: usize) -> String {
    let info = json!({"name": "sales", "default_branch": "main"});
    let all: Vec<_> = (0..changes)
        .map(
            |i| json!({"path": format!("f{i:04}"), "change": "added", "left": null, "right": null}),
        )
        .collect();
    let app = axum::Router::new()
        .route("/api/v1/repos/sales", get(async || axum::Json(info)))
        .route(
            "/api/v1/repos/sales/refs/{reference}",
            get(async || axum::Json(json!({"ref": "x", "commit": "ab".repeat(32)}))),
        )
        .route(
            "/api/v1/repos/sales/compare/{spec}",
            get(async || axum::Json(all)),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn a_server_without_pages_still_gives_a_whole_diff() {
    let url = server(2500).await;
    let client = Client::new(&url, Credentials::None).unwrap();
    let repo = client.repo("sales").await.unwrap();
    assert_eq!(repo.diff("main", "dev").await.unwrap().len(), 2500);

    // One page with all there is, so a stream asks only once.
    let page = repo.diff_page("main", "dev", Some("f0009"), 3).await;
    let page = page.unwrap();
    assert_eq!((page.items.len(), page.next), (2490, None));

    let repo: &dyn Repo = &repo;
    let streamed: Vec<_> = diff_stream(repo, "main", "dev")
        .try_collect()
        .await
        .unwrap();
    assert_eq!(streamed.len(), 2500);
}
