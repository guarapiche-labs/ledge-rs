//! The server's Prometheus metrics (#348): requests, latency, the cache and
//! the merge queue, as `/metrics` renders them. One test per process: the
//! metrics recorder is global.

use std::sync::Arc;

use ledge_rs_core::MergeQueueOptions;
use ledge_rs_server::identity::AuthMode;
use ledge_rs_server::observability::{QueueMetrics, init_metrics, record_cache};
use ledge_rs_server::{AppState, Catalog, router};
use reqwest::{Client, StatusCode};
use serde_json::json;

#[tokio::test]
async fn metrics_cover_requests_the_cache_and_the_merge_queue() {
    let handle = init_metrics();
    let catalog = Catalog::new(Arc::new(object_store::memory::InMemory::new()), "lake")
        .with_merge_queue(
            MergeQueueOptions::default(),
            Some(Arc::new(QueueMetrics::default())),
        );
    let cache = catalog.cache().clone();
    let state = Arc::new(AppState {
        catalog,
        auth: AuthMode::None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    let http = Client::new();
    let post = |path: &str, body: serde_json::Value| {
        let (http, url) = (http.clone(), format!("{base}{path}"));
        async move { http.post(url).json(&body).send().await.unwrap().status() }
    };

    assert_eq!(
        http.get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        post("/api/v1/repos", json!({"name": "sales"})).await,
        StatusCode::CREATED
    );
    assert_eq!(
        post("/api/v1/repos/sales/branches", json!({"name": "run"})).await,
        StatusCode::CREATED
    );
    let put = http
        .put(format!(
            "{base}/api/v1/repos/sales/branches/run/objects/a.csv"
        ))
        .body("x\n1\n")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::CREATED);
    assert_eq!(
        post(
            "/api/v1/repos/sales/branches/run/commits",
            json!({"message": "m"})
        )
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        post(
            "/api/v1/repos/sales/branches/main/merge",
            json!({"source": "run"})
        )
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        http.get(format!("{base}/api/v1/repos/nope"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    record_cache(&cache.stats());
    let text = handle.render();
    for want in [
        // requests, by route template and status
        r#"ledge_http_requests_total{method="GET",route="/healthz",status="200"} 1"#,
        r#"ledge_http_requests_total{method="POST",route="/api/v1/repos",status="201"} 1"#,
        r#"route="/api/v1/repos/{repo}/branches/{branch}/merge",status="201""#,
        r#"route="/api/v1/repos/{repo}",status="404""#,
        "ledge_http_request_duration_seconds_bucket",
        // the cache, at scrape time
        "ledge_cache_bytes ",
        "ledge_cache_max_bytes ",
        "ledge_cache_hits_total ",
        // the merge queue, with its own buckets for batch sizes
        r#"ledge_merge_batch_size_bucket{repo="sales",le="64"}"#,
        r#"ledge_merge_queue_wait_seconds_count{repo="sales"} 1"#,
        r#"ledge_merge_queue_waiting{repo="sales"} 0"#,
    ] {
        assert!(text.contains(want), "missing {want} in\n{text}");
    }
}
