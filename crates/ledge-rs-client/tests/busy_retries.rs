//! The client retries `503 concurrent-update` twice (design 0019, decided on
//! PR #323): the server guarantees nothing ran, so the request is sent again
//! after `Retry-After`. Any other 503 reaches the caller at once, and so does
//! a streamed body, which can't be replayed.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use bytes::Bytes;
use ledge_rs_client::{Client, Credentials};
use ledge_rs_core::{Error, ObjectOptions, Repo};

fn unavailable(kind: &str) -> axum::response::Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            ("retry-after", "1"),
            ("content-type", "application/problem+json"),
        ],
        format!(r#"{{"type":"…#{kind}","title":"{kind}","status":503,"detail":"busy"}}"#),
    )
        .into_response()
}

/// A server that answers `503 <kind>` to the first `refuse` requests to
/// create a repository or upload, then succeeds; it counts what it gets.
async fn stub(refuse: usize, kind: &'static str) -> (String, Arc<AtomicUsize>) {
    let seen = Arc::new(AtomicUsize::new(0));
    let gate = {
        let seen = seen.clone();
        move || seen.fetch_add(1, Ordering::SeqCst) < refuse
    };
    let (g1, g2) = (gate.clone(), gate);
    let app = axum::Router::new()
        .route(
            "/api/v1/repos",
            post(move || async move {
                if g1() {
                    unavailable(kind)
                } else {
                    (
                        StatusCode::CREATED,
                        axum::Json(serde_json::json!({"name": "sales", "default_branch": "main"})),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/api/v1/repos/sales",
            get(|| async {
                axum::Json(serde_json::json!({"name": "sales", "default_branch": "main"}))
            }),
        )
        .route(
            "/api/v1/repos/sales/branches/dev/objects/{*path}",
            put(move || async move {
                if g2() {
                    unavailable(kind)
                } else {
                    StatusCode::CREATED.into_response()
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn concurrent_update_is_retried_twice_after_retry_after() {
    let (base, seen) = stub(2, "concurrent-update").await;
    let client = Client::new(&base, Credentials::None).unwrap();
    let t = Instant::now();
    client.create_repo("sales", "main").await.unwrap();
    assert_eq!(
        seen.load(Ordering::SeqCst),
        3,
        "two refusals, then the success"
    );
    assert!(
        t.elapsed() >= Duration::from_secs(2),
        "waited Retry-After each time"
    );
}

#[tokio::test]
async fn a_third_concurrent_update_reaches_the_caller() {
    let (base, seen) = stub(usize::MAX, "concurrent-update").await;
    let client = Client::new(&base, Credentials::None).unwrap();
    let err = client.create_repo("sales", "main").await.unwrap_err();
    assert!(matches!(err, Error::ConcurrentUpdate(_)), "{err:?}");
    assert_eq!(
        seen.load(Ordering::SeqCst),
        3,
        "the first try and two retries"
    );
}

#[tokio::test]
async fn another_503_is_not_retried() {
    let (base, seen) = stub(1, "unavailable").await;
    let client = Client::new(&base, Credentials::None).unwrap();
    let err = client.create_repo("sales", "main").await.unwrap_err();
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "not retried: it may have run"
    );
    assert!(
        err.to_string().contains("busy"),
        "the problem's detail survives: {err}"
    );
}

#[tokio::test]
async fn a_streamed_body_is_not_retried() {
    let (base, seen) = stub(1, "concurrent-update").await;
    let client = Client::new(&base, Credentials::None).unwrap();
    let repo = client.repo("sales").await.unwrap();
    let body = futures::stream::iter([Ok(Bytes::from_static(b"x"))]);
    let err = repo
        .put_stream("dev", "a.bin", Box::pin(body), &ObjectOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ConcurrentUpdate(_)), "{err:?}");
    assert_eq!(seen.load(Ordering::SeqCst), 1, "a stream can't be replayed");
}
