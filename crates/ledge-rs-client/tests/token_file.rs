//! `Credentials::BearerFile` (#220): the token file is read once per TTL,
//! not on every request, and a `401` re-reads it once, so a token rotated in
//! place (a Kubernetes projected service-account token) never surfaces as an
//! error. Tested against a stub server that accepts only the current token
//! and records the tokens it is sent.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use ledge_rs_client::{Client, Credentials};
use ledge_rs_core::Error;

#[derive(Clone, Default)]
struct Stub {
    /// The token the server accepts (`None`: any).
    valid: Arc<Mutex<Option<String>>>,
    /// Every `Authorization` header received, in order.
    seen: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    async fn start(&self) -> String {
        let s = self.clone();
        let app = axum::Router::new().route(
            "/api/v1/whoami",
            get(move |h: HeaderMap| async move {
                let auth = h
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                s.seen.lock().unwrap().push(auth.clone());
                let ok = match &*s.valid.lock().unwrap() {
                    Some(t) => auth == format!("Bearer {t}"),
                    None => true,
                };
                if ok {
                    axum::Json(serde_json::json!({"name": "ci"})).into_response()
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        [("content-type", "application/problem+json")],
                        r#"{"type":"…#unauthenticated","title":"unauthenticated","status":401,"detail":"invalid token"}"#,
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn accept(&self, token: Option<&str>) {
        *self.valid.lock().unwrap() = token.map(str::to_owned);
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

fn token_file(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ledge-token-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("token")
}

/// Within the TTL, a rewritten file is not read again: the cached token is sent.
#[tokio::test]
async fn the_file_is_not_read_on_every_request() {
    let stub = Stub::default();
    let url = stub.start().await;
    let file = token_file("cached");
    std::fs::write(&file, "a\n").unwrap();
    let c = Client::new(&url, Credentials::BearerFile(file.clone())).unwrap();
    for _ in 0..3 {
        c.whoami().await.unwrap();
    }
    std::fs::write(&file, "b\n").unwrap();
    c.whoami().await.unwrap();
    assert_eq!(stub.seen(), vec!["Bearer a"; 4]);
}

/// A token rotated in place is picked up on the `401` it causes, and the
/// request is sent again once, so the caller never sees the error.
#[tokio::test]
async fn a_401_rereads_a_rotated_token() {
    let stub = Stub::default();
    let url = stub.start().await;
    let file = token_file("rotated");
    std::fs::write(&file, "a").unwrap();
    stub.accept(Some("a"));
    let c = Client::new(&url, Credentials::BearerFile(file.clone())).unwrap();
    c.whoami().await.unwrap();

    std::fs::write(&file, "b").unwrap();
    stub.accept(Some("b"));
    assert_eq!(c.whoami().await.unwrap()["name"], "ci");
    assert_eq!(stub.seen(), vec!["Bearer a", "Bearer a", "Bearer b"]);
    // and the new token is cached from then on
    c.whoami().await.unwrap();
    assert_eq!(stub.seen().last().unwrap(), "Bearer b");
}

/// If the file still holds the rejected token, the `401` is the caller's: no
/// retry (it would only count as another failed authentication).
#[tokio::test]
async fn an_unchanged_token_is_not_retried() {
    let stub = Stub::default();
    let url = stub.start().await;
    let file = token_file("unchanged");
    std::fs::write(&file, "a").unwrap();
    stub.accept(Some("z"));
    let c = Client::new(&url, Credentials::BearerFile(file)).unwrap();
    let err = c.whoami().await.unwrap_err();
    assert!(matches!(err, Error::Unauthenticated(_)), "{err:?}");
    assert_eq!(stub.seen(), vec!["Bearer a"]);
}

/// A missing file is an authentication error, as before.
#[tokio::test]
async fn a_missing_file_is_an_authentication_error() {
    let stub = Stub::default();
    let url = stub.start().await;
    let c = Client::new(
        &url,
        Credentials::BearerFile(token_file("missing").join("nope")),
    )
    .unwrap();
    let err = c.whoami().await.unwrap_err();
    assert!(matches!(err, Error::Unauthenticated(_)), "{err:?}");
    assert_eq!(stub.seen(), Vec::<String>::new());
}
