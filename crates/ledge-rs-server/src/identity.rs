//! Who is calling. Every `/api/v1` request is authenticated by middleware
//! that inserts a [`Principal`] into the request extensions.
//!
//! This module currently implements the development mode only
//! (`auth.mode = none`); OIDC and access keys plug into [`authenticate`].

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;

use crate::api::AppState;
use crate::error::ApiError;

/// An authenticated caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    /// Recorded as committer.
    pub name: String,
    /// May manage principals and repository settings.
    pub admin: bool,
}

impl Principal {
    /// The caller when authentication is disabled.
    #[must_use]
    pub fn anonymous() -> Self {
        Self {
            name: "anonymous".into(),
            admin: true,
        }
    }
}

/// How requests are authenticated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthMode {
    /// No authentication (local development only; logged loudly at startup).
    None,
}

/// Middleware: authenticate the request and attach its [`Principal`].
pub async fn authenticate(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let principal = match state.auth {
        AuthMode::None => Principal::anonymous(),
    };
    req.extensions_mut().insert(principal);
    Ok(next.run(req).await)
}

/// Reject non-admins.
pub fn require_admin(p: &Principal) -> Result<(), ApiError> {
    if p.admin {
        Ok(())
    } else {
        Err(ApiError::forbidden(format!("{} is not an admin", p.name)))
    }
}
