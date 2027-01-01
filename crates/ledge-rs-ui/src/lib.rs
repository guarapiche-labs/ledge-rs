//! Web UI for ledge-rs: browse repositories, branches, files and history,
//! review git-style diffs (text and row-level for tables), and run read-only
//! SQL over tabular files at any ref.
//!
//! Server-rendered HTML (maud), no JavaScript. The host mounts [`router`]
//! under a base path and, if it authenticates users, inserts a [`Viewer`]
//! into request extensions. `ledge-server` serves it at `/ui`; `ledge ui`
//! serves a local catalog.
//!
//! Design note: `docs/design/0003-web-ui.md`.

#![forbid(unsafe_code)]

mod diff;
mod pages;
mod sql;

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ledge_rs_core::{Error, Repo, Result};
use maud::{DOCTYPE, Html, html};

/// Where the UI finds repositories.
#[async_trait]
pub trait RepoSource: Send + Sync + 'static {
    /// Repository names, sorted.
    async fn repos(&self) -> Result<Vec<String>>;
    /// One repository.
    async fn repo(&self, name: &str) -> Result<Arc<dyn Repo>>;
}

#[async_trait]
impl RepoSource for ledge_rs_core::Catalog {
    async fn repos(&self) -> Result<Vec<String>> {
        self.list().await
    }
    async fn repo(&self, name: &str) -> Result<Arc<dyn Repo>> {
        Ok(Arc::new(self.get(name).await?))
    }
}

/// The signed-in user, inserted into request extensions by the host.
#[derive(Clone)]
pub struct Viewer {
    /// Display name.
    pub name: String,
    /// Sign-out URL, if the host has sessions.
    pub logout: Option<String>,
    /// Repositories as this user may see them (authorization applied by the
    /// host). `None`: the router's own source.
    pub source: Option<Arc<dyn RepoSource>>,
    /// Optional warning banner shown at the top of pages (e.g. expiring key).
    pub warning: Option<String>,
}

impl std::fmt::Debug for Viewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Viewer")
            .field("name", &self.name)
            .field("logout", &self.logout)
            .field("scoped", &self.source.is_some())
            .field("warning", &self.warning)
            .finish()
    }
}

/// Shared state of the UI handlers.
pub(crate) struct Ui {
    pub(crate) source: Arc<dyn RepoSource>,
    /// Absolute path the router is mounted at, without trailing slash (e.g. `/ui`).
    pub(crate) base: String,
}

/// The UI routes, to be mounted at `base` (e.g. `Router::nest("/ui", ...)`).
pub fn router(source: Arc<dyn RepoSource>, base: &str) -> Router {
    let ui = Arc::new(Ui {
        source,
        base: base.trim_end_matches('/').to_owned(),
    });
    Router::new()
        .route("/", get(pages::home))
        .route("/style.css", get(stylesheet))
        .route("/isotype.svg", get(|| async { svg(ISOTYPE_SVG) }))
        .route("/r/{repo}", get(pages::repo))
        .route("/r/{repo}/tree", get(pages::tree))
        .route("/r/{repo}/blob", get(pages::blob))
        .route("/r/{repo}/raw", get(pages::raw))
        .route("/r/{repo}/goto", get(pages::goto))
        .route("/r/{repo}/log", get(pages::log))
        .route("/r/{repo}/history", get(pages::history))
        .route("/r/{repo}/commit/{id}", get(pages::commit))
        .route("/r/{repo}/compare", get(pages::compare))
        .route("/r/{repo}/changes", get(pages::changes))
        .route("/r/{repo}/sql", get(pages::sql))
        .with_state(ui)
}

/// Mount the UI at `base` (e.g. `/ui`) on `app`; `{base}/` redirects to `{base}`.
pub fn mount<S: Clone + Send + Sync + 'static>(
    app: Router<S>,
    base: &str,
    source: Arc<dyn RepoSource>,
) -> Router<S> {
    let base = base.trim_end_matches('/').to_owned();
    let target = base.clone();
    app.nest(&base, router(source, &base).with_state(())).route(
        &format!("{base}/"),
        get(move || async move { axum::response::Redirect::permanent(&target) }),
    )
}

/// The stylesheet, for hosts that render their own pages (e.g. a login form).
pub const STYLESHEET: &str = include_str!("style.css");

async fn stylesheet() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        STYLESHEET,
    )
        .into_response()
}

/// A standalone page (no sidebar), e.g. for a host's login form.
#[must_use]
pub fn standalone_page(title: &str, stylesheet_href: &str, body: &Html) -> Html {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " · ledge" }
                link rel="stylesheet" href=(stylesheet_href);
            }
            body { (body) }
        }
    }
}

/// The ledge-rs isotype, a copy of `docs/assets/brand/isotype.svg`: the app
/// bar and the tab icon. A file, not inline markup: it carries its own
/// `<style>` and ids.
const ISOTYPE_SVG: &str = include_str!("assets/isotype.svg");

fn svg(body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

/// An error rendered as a page.
#[derive(Debug)]
pub(crate) struct UiError(pub(crate) Error);

impl From<Error> for UiError {
    fn from(e: Error) -> Self {
        Self(e)
    }
}

impl IntoResponse for UiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            Error::NotFound(_) => StatusCode::NOT_FOUND,
            Error::Invalid { .. } => StatusCode::BAD_REQUEST,
            Error::Unauthenticated(_) => StatusCode::UNAUTHORIZED,
            Error::Forbidden(_) => StatusCode::FORBIDDEN,
            // The object store failed (as the API reports it, design 0002).
            Error::Store(_) => StatusCode::BAD_GATEWAY,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        // The stylesheet is inlined: the error page does not know the base path.
        let body = html! {
            (DOCTYPE)
            html lang="en" {
                head { meta charset="utf-8"; title { "Error · ledge" } style { (Html::from_already_escaped_const(STYLESHEET)) } }
                body { main.login {
                    h1 { (status.as_u16()) " " (status.canonical_reason().unwrap_or("")) }
                    div.notice.error { (self.0.to_string()) }
                } }
            }
        };
        (status, body).into_response()
    }
}

pub(crate) type UiResult<T> = std::result::Result<T, UiError>;
