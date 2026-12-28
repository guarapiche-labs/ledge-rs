//! Errors as RFC 9457 `application/problem+json`.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ledge_rs_core::Error;
use serde_json::json;

/// An API error: an HTTP status, a stable `type` slug, and a message.
#[derive(Debug)]
pub struct ApiError {
    /// HTTP status.
    pub status: StatusCode,
    /// Stable machine-readable slug (the problem `type`).
    pub kind: &'static str,
    /// Human-readable detail.
    pub detail: String,
    /// Conflicting paths, for merge conflicts; changed paths, for `head-moved`.
    pub paths: Option<Vec<String>>,
    /// `head-moved`'s expected and actual heads (design 0017).
    pub heads: Option<Box<(String, String)>>,
    /// `Retry-After` in seconds (rate limits; 503 defaults to 1).
    pub retry_after: Option<u64>,
}

impl ApiError {
    /// A new error.
    pub fn new(status: StatusCode, kind: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status,
            kind,
            detail: detail.into(),
            paths: None,
            heads: None,
            retry_after: None,
        }
    }

    /// 422 invalid argument.
    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid-argument", detail)
    }

    /// 401 unauthenticated.
    pub fn unauthenticated(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthenticated", detail)
    }

    /// 403 forbidden.
    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", detail)
    }
}

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        let detail = e.to_string();
        let (status, kind) = match &e {
            Error::NotFound(_) => (StatusCode::NOT_FOUND, "not-found"),
            Error::AlreadyExists(_) => (StatusCode::CONFLICT, "already-exists"),
            Error::Conflict(_) => (StatusCode::CONFLICT, "merge-conflict"),
            Error::HeadMoved { .. } => (StatusCode::CONFLICT, "head-moved"),
            Error::DestinationDirty(_) => (StatusCode::CONFLICT, "dirty-branch"),
            Error::NoChanges(_) => (StatusCode::CONFLICT, "no-changes"),
            Error::NothingToMerge(_) => (StatusCode::CONFLICT, "nothing-to-merge"),
            Error::BranchProtected(_) => (StatusCode::FORBIDDEN, "branch-protected"),
            Error::ConcurrentUpdate(_) => (StatusCode::SERVICE_UNAVAILABLE, "concurrent-update"),
            Error::Invalid { .. } => (StatusCode::UNPROCESSABLE_ENTITY, "invalid-argument"),
            Error::Io(_) => (StatusCode::BAD_REQUEST, "bad-request-body"),
            Error::Unauthenticated(_) => (StatusCode::UNAUTHORIZED, "unauthenticated"),
            Error::Forbidden(_) => (StatusCode::FORBIDDEN, "forbidden"),
            Error::RangeNotSatisfiable { .. } => {
                (StatusCode::RANGE_NOT_SATISFIABLE, "range-not-satisfiable")
            }
            Error::CommitCollected(_) => (StatusCode::GONE, "commit-collected"),
            _ => (StatusCode::BAD_GATEWAY, "storage-error"),
        };
        let (paths, heads) = match e {
            Error::Conflict(p) => (Some(p), None),
            Error::HeadMoved {
                expected,
                head,
                paths,
                ..
            } => (
                Some(paths),
                Some(Box::new((expected.to_string(), head.to_string()))),
            ),
            _ => (None, None),
        };
        Self {
            status,
            kind,
            detail,
            paths,
            heads,
            retry_after: None,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::warn!(status = %self.status, kind = self.kind, detail = %self.detail, "request failed");
        }
        let mut body = json!({
            "type": format!("https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/errors.md#{}", self.kind),
            "title": self.kind,
            "status": self.status.as_u16(),
            "detail": self.detail,
        });
        if let Some(p) = self.paths {
            body["paths"] = json!(p);
        }
        if let Some(heads) = self.heads {
            let (expected, head) = *heads;
            body["expected"] = json!(expected);
            body["head"] = json!(head);
        }
        let mut resp = (self.status, body.to_string()).into_response();
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        match self.status {
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS => {
                let secs = self.retry_after.unwrap_or(1).to_string();
                h.insert(
                    header::RETRY_AFTER,
                    HeaderValue::from_str(&secs).expect("digits are a valid header value"),
                );
            }
            StatusCode::UNAUTHORIZED => {
                h.insert(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static("Bearer, Basic realm=\"ledge\""),
                );
            }
            _ => {}
        }
        resp
    }
}

/// Result alias for handlers.
pub type ApiResult<T> = Result<T, ApiError>;
