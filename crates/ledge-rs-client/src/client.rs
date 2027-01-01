//! [`Client`]: one ledge-server, its repositories and its admin endpoints.

use std::sync::Arc;

use ledge_rs_core::{Error, Result};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use serde_json::{Value, json};

use crate::credentials::{Credentials, TOKEN_FILE_TTL, TokenFile};
use crate::direct::{BUCKET_CONNECT_TIMEOUT, DirectReadMode, DirectState, build_bucket_http};
use crate::http::{
    BUSY_RETRIES, RATE_LIMIT_RETRIES, concurrent_update, problem, retry_after, transport,
};
use crate::remote::RemoteRepository;
use crate::wire::{parse, str_field};

/// A connection to one `ledge-server`.
#[derive(Clone, Debug)]
pub struct Client {
    pub(crate) http: reqwest::Client,
    pub(crate) bucket_http: reqwest::Client,
    pub(crate) base: Url,
    pub(crate) creds: Arc<Credentials>,
    pub(crate) token_file: Arc<TokenFile>,
    pub(crate) direct: Arc<DirectState>,
}

impl Client {
    /// A client for the server at `base_url` (e.g. `https://ledge.example.com`,
    /// optionally with a path prefix).
    pub fn new(base_url: &str, creds: Credentials) -> Result<Self> {
        let base = Url::parse(base_url).map_err(|e| Error::Invalid {
            what: "server URL".into(),
            value: format!("{base_url}: {e}"),
        })?;
        let http = reqwest::Client::builder()
            .user_agent(concat!("ledge-rs-client/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| transport(&e))?;
        let bucket_http = build_bucket_http(BUCKET_CONNECT_TIMEOUT)?;
        Ok(Self {
            http,
            bucket_http,
            base,
            creds: Arc::new(creds),
            token_file: Arc::new(TokenFile::new(TOKEN_FILE_TTL)),
            direct: Arc::new(DirectState::new(DirectReadMode::default())),
        })
    }

    /// Configure direct bucket reads (design 0028, #42). Defaults to
    /// [`DirectReadMode::Auto`].
    #[must_use]
    pub fn with_direct_reads(mut self, mode: DirectReadMode) -> Self {
        self.direct = Arc::new(DirectState::new(mode));
        self
    }

    /// Current direct-read mode.
    #[must_use]
    pub fn direct_reads(&self) -> DirectReadMode {
        self.direct.mode
    }

    /// The `Authorization` header to send, if any. A token file is read again
    /// only past its TTL, or if `reread` (after a `401`).
    pub(crate) async fn auth_header(&self, reread: bool) -> Result<Option<String>> {
        match &*self.creds {
            Credentials::BearerFile(path) => Ok(Some(self.token_file.header(path, reread).await?)),
            creds => Ok(creds.fixed_header()),
        }
    }

    /// `<base>/api/v1/<segments…>`; each segment is percent-encoded on its own.
    pub(crate) fn url(&self, segments: &[&str]) -> Url {
        let mut u = self.base.clone();
        {
            let mut s = u.path_segments_mut().expect("http(s) URL");
            s.pop_if_empty().push("api").push("v1");
            for seg in segments {
                s.push(seg);
            }
        }
        u
    }

    /// Send `req` with credentials. If the request can be replayed (a
    /// streamed body can't; its response is returned as is):
    /// - a `429` means the server did not run the request (design 0014), so
    ///   it is sent again after `Retry-After`, up to [`RATE_LIMIT_RETRIES`]
    ///   times;
    /// - a `401` with a token file re-reads the file, and sends the request
    ///   once more if the token changed (#220). An unchanged token is not
    ///   retried: that would only count as another failed authentication.
    pub(crate) async fn execute(&self, mut req: RequestBuilder) -> Result<Response> {
        let mut attempt = 0;
        let mut busy = 0;
        let mut reauthenticated = false;
        loop {
            let auth = self.auth_header(false).await?;
            let again = req.try_clone();
            let this = match &auth {
                Some(h) => req.header("authorization", h),
                None => req,
            };
            let resp = this.send().await.map_err(|e| transport(&e))?;
            let Some(next) = again else {
                return Ok(resp);
            };
            match resp.status() {
                StatusCode::TOO_MANY_REQUESTS if attempt < RATE_LIMIT_RETRIES => {
                    let wait = retry_after(&resp, attempt);
                    // Release the response, and with it the connection,
                    // before waiting, not after (RC-11).
                    drop(resp);
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                StatusCode::SERVICE_UNAVAILABLE if busy < BUSY_RETRIES => {
                    // Only `concurrent-update` promises nothing ran; any
                    // other 503 goes back to the caller as it came.
                    let wait = retry_after(&resp, busy);
                    let (resp, is_busy) = concurrent_update(resp).await?;
                    if !is_busy {
                        return Ok(resp);
                    }
                    tokio::time::sleep(wait).await;
                    busy += 1;
                }
                StatusCode::UNAUTHORIZED
                    if !reauthenticated && matches!(*self.creds, Credentials::BearerFile(_)) =>
                {
                    reauthenticated = true;
                    // The next try uses the token cached by this re-read.
                    match self.auth_header(true).await {
                        Ok(fresh) if fresh != auth => {}
                        _ => return Ok(resp),
                    }
                }
                _ => return Ok(resp),
            }
            req = next;
        }
    }

    pub(crate) async fn send(&self, req: RequestBuilder) -> Result<Response> {
        let resp = self.execute(req).await?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(problem(resp).await)
        }
    }

    pub(crate) async fn json(
        &self,
        method: Method,
        url: Url,
        body: Option<Value>,
    ) -> Result<Value> {
        let mut req = self.http.request(method, url);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = self.send(req).await?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        resp.json().await.map_err(|e| transport(&e))
    }

    /// Role bindings (global admins only): a JSON array of
    /// `{id, subject: {kind, name}, role, scope, created_by, created_ms}`.
    pub async fn list_access(&self) -> Result<Value> {
        self.json(Method::GET, self.url(&["access"]), None).await
    }

    /// Grant `role` to a subject (`kind`: `user`, `group` or `service`) at
    /// `scope` (`*` or a repository-name glob). Returns the binding.
    pub async fn grant_access(
        &self,
        kind: &str,
        name: &str,
        role: &str,
        scope: &str,
    ) -> Result<Value> {
        self.json(
            Method::POST,
            self.url(&["access"]),
            Some(json!({"subject": {"kind": kind, "name": name}, "role": role, "scope": scope})),
        )
        .await
    }

    /// Revoke a binding by id.
    pub async fn revoke_access(&self, id: &str) -> Result<()> {
        self.json(Method::DELETE, self.url(&["access", id]), None)
            .await
            .map(|_| ())
    }

    /// Who the server thinks we are: `{name, admin, kind, roles}`.
    pub async fn whoami(&self) -> Result<Value> {
        self.json(Method::GET, self.url(&["whoami"]), None).await
    }

    /// Read events from the server's storage audit sink (global admins only):
    /// `{storage_enabled, events}`.
    pub async fn audit_log(
        &self,
        since: Option<&str>,
        repo: Option<&str>,
        kind: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value> {
        let mut url = self.url(&["audit"]);
        {
            let mut q = url.query_pairs_mut();
            if let Some(s) = since {
                q.append_pair("since", s);
            }
            if let Some(r) = repo {
                q.append_pair("repo", r);
            }
            if let Some(k) = kind {
                q.append_pair("kind", k);
            }
            if let Some(n) = limit {
                q.append_pair("limit", &n.to_string());
            }
        }
        self.json(Method::GET, url, None).await
    }

    /// Repository names.
    pub async fn list_repos(&self) -> Result<Vec<String>> {
        parse(
            self.json(Method::GET, self.url(&["repos"]), None).await?,
            "repos",
        )
    }

    /// Create a repository.
    pub async fn create_repo(&self, name: &str, default_branch: &str) -> Result<RemoteRepository> {
        let v = self
            .json(
                Method::POST,
                self.url(&["repos"]),
                Some(json!({"name": name, "default_branch": default_branch})),
            )
            .await?;
        self.repo_from(name, &v)
    }

    /// Open a repository.
    pub async fn repo(&self, name: &str) -> Result<RemoteRepository> {
        let v = self
            .json(Method::GET, self.url(&["repos", name]), None)
            .await?;
        self.repo_from(name, &v)
    }

    /// Delete a repository (admin only).
    pub async fn delete_repo(&self, name: &str) -> Result<()> {
        self.json(Method::DELETE, self.url(&["repos", name]), None)
            .await
            .map(|_| ())
    }

    pub(crate) fn repo_from(&self, name: &str, v: &Value) -> Result<RemoteRepository> {
        Ok(RemoteRepository {
            client: self.clone(),
            name: name.to_owned(),
            default_branch: str_field(v, "default_branch")?,
        })
    }
}
