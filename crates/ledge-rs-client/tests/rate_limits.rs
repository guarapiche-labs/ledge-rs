//! The client retries a `429` (design 0014): the server didn't run the
//! request, so it is sent again after `Retry-After`. Streamed bodies can't be
//! replayed, so their `429` reaches the caller. Tested against a stub server
//! that answers `429` on demand.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use bytes::Bytes;
use ledge_rs_client::{Client, Credentials};
use ledge_rs_core::{Error, ObjectOptions, Repo};

/// A server whose every route answers `429` (with `Retry-After: 1`) to the
/// first `refuse` requests, then succeeds; it counts the requests it gets.
async fn stub(refuse: usize) -> (String, Arc<AtomicUsize>) {
    let seen = Arc::new(AtomicUsize::new(0));
    let gate = {
        let seen = seen.clone();
        move || seen.fetch_add(1, Ordering::SeqCst) < refuse
    };
    let limited = || {
        (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "1"), ("content-type", "application/problem+json")],
            r#"{"type":"…#rate-limited","title":"rate-limited","status":429,"detail":"rate limit exceeded"}"#,
        )
            .into_response()
    };
    let (g1, g2, g3) = (gate.clone(), gate.clone(), gate);
    let app = axum::Router::new()
        .route(
            "/api/v1/whoami",
            get(move || async move {
                if g1() {
                    limited()
                } else {
                    axum::Json(serde_json::json!({"name": "ci"})).into_response()
                }
            }),
        )
        .route(
            "/api/v1/repos",
            post(move || async move {
                if g2() {
                    limited()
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
                if g3() {
                    limited()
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

/// Two `429`s, then success: the call succeeds after waiting about
/// `Retry-After` each time.
#[tokio::test]
async fn a_429_is_retried_after_retry_after() {
    let (url, seen) = stub(2).await;
    let c = Client::new(&url, Credentials::None).unwrap();
    let t0 = Instant::now();
    let me = c.whoami().await.unwrap();
    assert_eq!(me["name"], "ci");
    assert_eq!(seen.load(Ordering::SeqCst), 3);
    assert!(t0.elapsed() >= Duration::from_secs(2), "{:?}", t0.elapsed());
}

/// After three retries the `429` is returned, as the core's remote error.
#[tokio::test]
async fn retries_are_bounded() {
    let (url, seen) = stub(usize::MAX).await;
    let c = Client::new(&url, Credentials::None).unwrap();
    let err = c.whoami().await.unwrap_err();
    assert!(
        matches!(&err, Error::Remote { status: 429, kind, .. } if kind == "rate-limited"),
        "{err:?}"
    );
    assert_eq!(seen.load(Ordering::SeqCst), 4, "one try and three retries");
}

/// A streamed upload can't be sent twice, so its `429` is the caller's.
#[tokio::test]
async fn a_streamed_upload_is_not_retried() {
    let (url, seen) = stub(usize::MAX).await;
    let c = Client::new(&url, Credentials::None).unwrap();
    let repo = c.repo("sales").await.unwrap();
    let body = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from("b"))]);
    let err = repo
        .put_stream("dev", "b.txt", Box::pin(body), &ObjectOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(&err, Error::Remote { status: 429, .. }), "{err:?}");
    assert_eq!(seen.load(Ordering::SeqCst), 1, "not retried");
}
