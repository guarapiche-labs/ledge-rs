#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use bytes::Bytes;
use ledge_rs_core::{
    ByteRange, ByteStream, Change, Commit, CommitId, CopyOptions, DataCheck, Entry, Error,
    FsckOptions, FsckProblem, FsckReport, GcOptions, GcReport, Listing, MergeOptions,
    MergeStrategy, ObjectOptions, ProblemKind, Repo, ResetScope, Result, SignatureProblem,
    SignatureReport, UploadStream,
};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use serde_json::{Value, json};

/// How the client authenticates.
#[derive(Clone, Debug, Default)]
pub enum Credentials {
    /// No `Authorization` header (servers with `--auth none`).
    #[default]
    None,
    /// An OIDC bearer token.
    Bearer(String),
    /// A file holding a bearer token. It is read at most once a minute, and
    /// again when the server answers `401`, so a token rotated in place (a
    /// Kubernetes projected service-account token) is picked up without an
    /// error (#220).
    BearerFile(PathBuf),
    /// A service principal's access key.
    AccessKey {
        /// Public key id.
        access_key_id: String,
        /// Secret.
        secret: String,
    },
}

impl Credentials {
    /// From the environment: `LEDGE_TOKEN`, else `LEDGE_TOKEN_FILE`, else
    /// `LEDGE_ACCESS_KEY_ID` + `LEDGE_SECRET_ACCESS_KEY`, else none.
    #[must_use]
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(t) = var("LEDGE_TOKEN") {
            Self::Bearer(t)
        } else if let Some(f) = var("LEDGE_TOKEN_FILE") {
            Self::BearerFile(f.into())
        } else if let (Some(id), Some(secret)) =
            (var("LEDGE_ACCESS_KEY_ID"), var("LEDGE_SECRET_ACCESS_KEY"))
        {
            Self::AccessKey {
                access_key_id: id,
                secret,
            }
        } else {
            Self::None
        }
    }

    /// The `Authorization` header of credentials that don't come from a file
    /// (a file's token is read by [`TokenFile`]).
    fn fixed_header(&self) -> Option<String> {
        match self {
            Self::None | Self::BearerFile(_) => None,
            Self::Bearer(t) => Some(format!("Bearer {t}")),
            Self::AccessKey {
                access_key_id,
                secret,
            } => Some(format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD
                    .encode(format!("{access_key_id}:{secret}"))
            )),
        }
    }
}

/// How long a token read from a file is used before the file is read again
/// (#220). Projected service-account tokens rotate about hourly; a rotation
/// inside this window is caught by the `401` it causes.
const TOKEN_FILE_TTL: Duration = Duration::from_secs(60);

/// The header for [`Credentials::BearerFile`], read with `tokio::fs` and
/// cached for a TTL. Clones of a [`Client`] share it.
#[derive(Debug)]
struct TokenFile {
    ttl: Duration,
    cached: tokio::sync::Mutex<Option<(String, std::time::Instant)>>,
}

impl TokenFile {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            cached: tokio::sync::Mutex::new(None),
        }
    }

    /// The header from `path`: the cached one within the TTL, unless
    /// `reread`. One task reads at a time; the others then use its result.
    async fn header(&self, path: &std::path::Path, reread: bool) -> Result<String> {
        let mut cached = self.cached.lock().await;
        if !reread
            && let Some((h, at)) = &*cached
            && at.elapsed() < self.ttl
        {
            return Ok(h.clone());
        }
        let t = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| Error::Unauthenticated(format!("{}: {e}", path.display())))?;
        let h = format!("Bearer {}", t.trim());
        *cached = Some((h.clone(), std::time::Instant::now()));
        Ok(h)
    }
}

/// A connection to one `ledge-server`.
#[derive(Clone, Debug)]
pub struct Client {
    http: reqwest::Client,
    base: Url,
    creds: Arc<Credentials>,
    token_file: Arc<TokenFile>,
}

fn transport(e: &reqwest::Error) -> Error {
    Error::Remote {
        status: e.status().map_or(0, |s| s.as_u16()),
        kind: "transport".into(),
        detail: e.to_string(),
    }
}

/// Times a request refused with `429` is sent again (design 0014).
const RATE_LIMIT_RETRIES: u32 = 3;
/// The longest wait between those tries, whatever `Retry-After` says.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

/// How long to wait before retrying a `429`: its `Retry-After` seconds
/// (1 s if absent), capped at [`MAX_RETRY_WAIT`], plus up to 250 ms of
/// jitter so clients limited together don't retry together.
fn retry_after(resp: &Response, attempt: u32) -> Duration {
    let secs = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1);
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos())
        .wrapping_add(attempt.wrapping_mul(7_919))
        % 250;
    Duration::from_secs(secs).min(MAX_RETRY_WAIT) + Duration::from_millis(u64::from(jitter))
}

/// Map a problem+json response to the core error it came from.
///
/// The server's `detail` is usually the core error's message, which wraps
/// the error's value (`not found: ref x`). The value is taken back out
/// before rebuilding the error, so its message isn't wrapped twice (#80).
/// Details the server wrote itself pass through unchanged.
async fn problem(resp: Response) -> Error {
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    let kind = body["title"].as_str().unwrap_or("").to_owned();
    let detail = body["detail"]
        .as_str()
        .unwrap_or(status.as_str())
        .to_owned();
    let inner = |prefix: &str, suffix: &str| -> String {
        detail
            .strip_prefix(prefix)
            .and_then(|d| d.strip_suffix(suffix))
            .unwrap_or(&detail)
            .to_owned()
    };
    match kind.as_str() {
        "not-found" | "object-not-found" => Error::NotFound(inner("not found: ", "")),
        "already-exists" => Error::AlreadyExists(inner("already exists: ", "")),
        "merge-conflict" => Error::Conflict(body["paths"].as_array().map_or_default(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })),
        "dirty-branch" => {
            Error::DestinationDirty(inner("destination branch ", " has uncommitted changes"))
        }
        "no-changes" => Error::NoChanges(inner("no changes to commit on branch ", "")),
        "nothing-to-merge" => Error::NothingToMerge(inner("nothing to merge: ", "")),
        "branch-protected" => {
            Error::BranchProtected(inner("branch ", " is protected: it accepts only merges"))
        }
        "concurrent-update" => {
            Error::ConcurrentUpdate(inner("branch ", " was updated concurrently; retry"))
        }
        "invalid-argument" => invalid(&detail),
        "unauthenticated" => Error::Unauthenticated(inner("unauthenticated: ", "")),
        "forbidden" => Error::Forbidden(inner("forbidden: ", "")),
        "commit-collected" => match inner(
            "commit ",
            " was garbage-collected: some of its data was deleted",
        )
        .parse()
        {
            Ok(id) => Error::CommitCollected(id),
            Err(_) => Error::Remote {
                status: status.as_u16(),
                kind,
                detail,
            },
        },
        _ => Error::Remote {
            status: status.as_u16(),
            kind,
            detail,
        },
    }
}

/// `invalid <what>: "<value>"` (the core error's message) back into
/// `Error::Invalid`; any other detail becomes an invalid "argument".
fn invalid(detail: &str) -> Error {
    let parsed = detail.strip_prefix("invalid ").and_then(|rest| {
        let (what, value) = rest.split_once(": \"")?;
        // the value is Rust-debug-quoted; JSON string syntax covers the usual escapes
        let value = serde_json::from_str::<String>(&format!("\"{value}"))
            .ok()
            .or_else(|| value.strip_suffix('"').map(str::to_owned))?;
        Some((what.to_owned(), value))
    });
    match parsed {
        Some((what, value)) => Error::Invalid {
            what: what.into(),
            value,
        },
        None => Error::Invalid {
            what: "argument".into(),
            value: detail.to_owned(),
        },
    }
}

fn parse<T: serde::de::DeserializeOwned>(v: Value, what: &str) -> Result<T> {
    serde_json::from_value(v).map_err(|e| Error::Remote {
        status: 200,
        kind: "decode".into(),
        detail: format!("{what}: {e}"),
    })
}

/// The `count` of a copy, move or recursive delete.
fn count(v: &Value) -> Result<usize> {
    let n = v["count"].as_u64().ok_or_else(|| Error::Remote {
        status: 200,
        kind: "decode".into(),
        detail: "missing field count".into(),
    })?;
    Ok(usize::try_from(n).unwrap_or(usize::MAX))
}

fn str_field(v: &Value, k: &str) -> Result<String> {
    v[k].as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Remote {
            status: 200,
            kind: "decode".into(),
            detail: format!("missing field {k}"),
        })
}

const fn default_commit_format() -> u32 {
    1
}

#[derive(serde::Deserialize)]
struct WireCommit {
    id: CommitId,
    #[serde(default = "default_commit_format")]
    format: u32,
    parents: Vec<CommitId>,
    tree: ledge_rs_core::TreeId,
    generation: u64,
    message: String,
    committer: String,
    #[serde(default)]
    author: Option<String>,
    time_ms: i64,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    #[serde(default)]
    signature: Option<ledge_rs_core::CommitSignature>,
}

fn commit_from(v: &Value) -> Result<(CommitId, Commit)> {
    let w: WireCommit = parse(v.clone(), "commit")?;
    let author = w.author.filter(|a| a != &w.committer);
    Ok((
        w.id,
        Commit {
            format: w.format,
            parents: w.parents,
            tree: w.tree,
            generation: w.generation,
            message: w.message,
            committer: w.committer,
            author,
            time_ms: w.time_ms,
            metadata: w.metadata,
            signature: w.signature,
        },
    ))
}

#[derive(serde::Deserialize)]
struct WireChange {
    path: String,
    #[serde(default)]
    left: Option<Entry>,
    #[serde(default)]
    right: Option<Entry>,
}

fn change_from(v: &Value) -> Result<Change> {
    let w: WireChange = parse(v.clone(), "change")?;
    Ok(Change {
        path: w.path,
        left: w.left,
        right: w.right,
    })
}

/// How often a streaming read retries when the object changes between its
/// `stat` and its `GET`.
const READ_ATTEMPTS: usize = 3;

/// Whether a `GET` response carries the bytes of `entry` (`ETag` = checksum).
fn etag_is(resp: &Response, entry: &Entry) -> bool {
    resp.headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_matches('"') == entry.checksum)
}

fn byte_stream(resp: Response) -> ByteStream {
    use futures::{StreamExt as _, TryStreamExt as _};
    resp.bytes_stream().map_err(|e| transport(&e)).boxed()
}

fn with_object_headers(mut req: RequestBuilder, opts: &ObjectOptions) -> RequestBuilder {
    if let Some(ct) = &opts.content_type {
        req = req.header("content-type", ct);
    }
    for (k, v) in &opts.metadata {
        req = req.header(format!("x-ledge-meta-{k}"), v);
    }
    req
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
        Ok(Self {
            http,
            base,
            creds: Arc::new(creds),
            token_file: Arc::new(TokenFile::new(TOKEN_FILE_TTL)),
        })
    }

    /// The `Authorization` header to send, if any. A token file is read again
    /// only past its TTL, or if `reread` (after a `401`).
    async fn auth_header(&self, reread: bool) -> Result<Option<String>> {
        match &*self.creds {
            Credentials::BearerFile(path) => Ok(Some(self.token_file.header(path, reread).await?)),
            creds => Ok(creds.fixed_header()),
        }
    }

    /// `<base>/api/v1/<segments…>`; each segment is percent-encoded on its own.
    fn url(&self, segments: &[&str]) -> Url {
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
    async fn execute(&self, mut req: RequestBuilder) -> Result<Response> {
        let mut attempt = 0;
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

    async fn send(&self, req: RequestBuilder) -> Result<Response> {
        let resp = self.execute(req).await?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(problem(resp).await)
        }
    }

    async fn json(&self, method: Method, url: Url, body: Option<Value>) -> Result<Value> {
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

    fn repo_from(&self, name: &str, v: &Value) -> Result<RemoteRepository> {
        Ok(RemoteRepository {
            client: self.clone(),
            name: name.to_owned(),
            default_branch: str_field(v, "default_branch")?,
        })
    }
}

/// A repository served by `ledge-server`.
#[derive(Clone, Debug)]
pub struct RemoteRepository {
    client: Client,
    name: String,
    default_branch: String,
}

impl RemoteRepository {
    /// Repository name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    fn url(&self, rest: &[&str]) -> Url {
        let mut segs = vec!["repos", self.name.as_str()];
        segs.extend_from_slice(rest);
        self.client.url(&segs)
    }

    /// URL for an object path: each `/`-separated part is its own segment.
    fn object_url(&self, head: &[&str], path: &str) -> Url {
        let mut segs: Vec<&str> = head.to_vec();
        segs.extend(path.split('/'));
        self.url(&segs)
    }

    /// `GET` an object with extra headers. `None` if there is no object at
    /// the path (a missing repository, branch or ref is an error).
    async fn object_get(
        &self,
        reference: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Result<Option<Response>> {
        let url = self.object_url(&["refs", reference, "objects"], path);
        let mut req = self.client.http.get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = self.client.execute(req).await?;
        if resp.status().is_success() {
            return Ok(Some(resp));
        }
        if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            let size = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes */"))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            return Err(Error::RangeNotSatisfiable { size });
        }
        match problem(resp).await {
            Error::NotFound(d) if d.starts_with("no object at") => Ok(None),
            other => Err(other),
        }
    }

    async fn call(&self, method: Method, rest: &[&str], body: Option<Value>) -> Result<Value> {
        self.client.json(method, self.url(rest), body).await
    }

    async fn commit_call(&self, rest: &[&str], body: Value) -> Result<CommitId> {
        let v = self.call(Method::POST, rest, Some(body)).await?;
        Ok(commit_from(&v)?.0)
    }

    /// Fetch every page of a paginated listing.
    async fn pages(
        &self,
        rest: &[&str],
        key: &str,
        query: &[(&str, String)],
        max: usize,
    ) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut url = self.url(rest);
            {
                let mut q = url.query_pairs_mut();
                for (k, v) in query {
                    q.append_pair(k, v);
                }
                if let Some(a) = &after {
                    q.append_pair("after", a);
                }
            }
            let v = self.client.json(Method::GET, url, None).await?;
            out.extend(v[key].as_array().cloned().unwrap_or_default());
            match v["next"].as_str() {
                Some(n) if out.len() < max => after = Some(n.to_owned()),
                _ => break,
            }
        }
        out.truncate(max);
        Ok(out)
    }
}

#[async_trait]
impl Repo for RemoteRepository {
    fn default_branch(&self) -> &str {
        &self.default_branch
    }

    async fn branches(&self) -> Result<Vec<String>> {
        let v = self.call(Method::GET, &["branches"], None).await?;
        let mut names: Vec<String> = v.as_array().map_or_default(|a| {
            a.iter()
                .filter_map(|b| b["name"].as_str().map(str::to_owned))
                .collect()
        });
        names.sort();
        Ok(names)
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<CommitId> {
        let v = self
            .call(
                Method::POST,
                &["branches"],
                Some(json!({"name": name, "start": from})),
            )
            .await?;
        str_field(&v, "commit")?.parse()
    }

    async fn delete_branch(&self, name: &str) -> Result<()> {
        self.call(Method::DELETE, &["branches", name], None)
            .await
            .map(|_| ())
    }

    async fn tags(&self) -> Result<Vec<(String, CommitId)>> {
        let v = self.call(Method::GET, &["tags"], None).await?;
        v.as_array().map_or_else(
            || Ok(Vec::new()),
            |a| {
                a.iter()
                    .map(|t| Ok((str_field(t, "name")?, str_field(t, "commit")?.parse()?)))
                    .collect()
            },
        )
    }

    async fn create_tag(&self, name: &str, reference: &str) -> Result<CommitId> {
        let v = self
            .call(
                Method::POST,
                &["tags"],
                Some(json!({"name": name, "ref": reference})),
            )
            .await?;
        str_field(&v, "commit")?.parse()
    }

    async fn delete_tag(&self, name: &str) -> Result<()> {
        self.call(Method::DELETE, &["tags", name], None)
            .await
            .map(|_| ())
    }

    async fn resolve(&self, reference: &str) -> Result<CommitId> {
        let v = self.call(Method::GET, &["refs", reference], None).await?;
        str_field(&v, "commit")?.parse()
    }

    async fn commit_info(&self, id: CommitId) -> Result<Commit> {
        let v = self
            .call(Method::GET, &["commits", &id.to_string()], None)
            .await?;
        Ok(commit_from(&v)?.1)
    }

    async fn log(&self, reference: &str, limit: usize) -> Result<Vec<(CommitId, Commit)>> {
        let page = limit.clamp(1, 1000).to_string();
        self.pages(
            &["refs", reference, "log"],
            "commits",
            &[("limit", page)],
            limit,
        )
        .await?
        .iter()
        .map(commit_from)
        .collect()
    }

    async fn history(
        &self,
        reference: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<(CommitId, Commit)>> {
        let page = limit.clamp(1, 1000).to_string();
        self.pages(
            &["refs", reference, "log"],
            "commits",
            &[("limit", page), ("path", path.to_owned())],
            limit,
        )
        .await?
        .iter()
        .map(commit_from)
        .collect()
    }

    async fn put(
        &self,
        branch: &str,
        path: &str,
        bytes: Bytes,
        opts: &ObjectOptions,
    ) -> Result<Entry> {
        let url = self.object_url(&["branches", branch, "objects"], path);
        let req = with_object_headers(self.client.http.put(url), opts).body(bytes);
        let v: Value = self
            .client
            .send(req)
            .await?
            .json()
            .await
            .map_err(|e| transport(&e))?;
        parse(v["entry"].clone(), "entry")
    }

    async fn put_stream(
        &self,
        branch: &str,
        path: &str,
        body: UploadStream,
        opts: &ObjectOptions,
    ) -> Result<Entry> {
        let url = self.object_url(&["branches", branch, "objects"], path);
        let req = with_object_headers(self.client.http.put(url), opts)
            .body(reqwest::Body::wrap_stream(body));
        let v: Value = self
            .client
            .send(req)
            .await?
            .json()
            .await
            .map_err(|e| transport(&e))?;
        parse(v["entry"].clone(), "entry")
    }

    async fn delete(&self, branch: &str, path: &str) -> Result<()> {
        let url = self.object_url(&["branches", branch, "objects"], path);
        self.client
            .json(Method::DELETE, url, None)
            .await
            .map(|_| ())
    }

    async fn get(&self, reference: &str, path: &str) -> Result<Option<Bytes>> {
        match self.object_get(reference, path, &[]).await? {
            Some(resp) => resp.bytes().await.map(Some).map_err(|e| transport(&e)),
            None => Ok(None),
        }
    }

    async fn read_stream(
        &self,
        reference: &str,
        path: &str,
    ) -> Result<Option<(Entry, ByteStream)>> {
        // The GET response does not carry the whole entry, so take it from
        // `stat` and check that the bytes are still that entry's (ETag).
        for _ in 0..READ_ATTEMPTS {
            let Some(entry) = self.stat(reference, path).await? else {
                return Ok(None);
            };
            let Some(resp) = self.object_get(reference, path, &[]).await? else {
                return Ok(None); // deleted in between
            };
            if etag_is(&resp, &entry) {
                return Ok(Some((entry, byte_stream(resp))));
            }
        }
        Err(Error::ConcurrentUpdate(format!("{reference}:{path}")))
    }

    async fn read_range(
        &self,
        reference: &str,
        path: &str,
        range: ByteRange,
    ) -> Result<Option<(Entry, std::ops::Range<u64>, ByteStream)>> {
        for _ in 0..READ_ATTEMPTS {
            let Some(entry) = self.stat(reference, path).await? else {
                return Ok(None);
            };
            let r = range.resolve(entry.size)?;
            let spec = format!("bytes={}-{}", r.start, r.end - 1);
            let etag = format!("\"{}\"", entry.checksum);
            let headers = [("range", spec.as_str()), ("if-range", etag.as_str())];
            match self.object_get(reference, path, &headers).await {
                Ok(Some(resp)) if resp.status() == StatusCode::PARTIAL_CONTENT => {
                    return Ok(Some((entry, r, byte_stream(resp))));
                }
                // 200: If-Range failed, the object changed; 416: it shrank.
                Ok(Some(_)) | Err(Error::RangeNotSatisfiable { .. }) => {}
                Ok(None) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Err(Error::ConcurrentUpdate(format!("{reference}:{path}")))
    }

    async fn get_range(
        &self,
        reference: &str,
        path: &str,
        range: ByteRange,
    ) -> Result<Option<Bytes>> {
        let spec = match range {
            ByteRange::Bounded { start, end } if end <= start => {
                // the embedded backend's answer (invalid range), without a request
                return range.resolve(u64::MAX).map(|_| None);
            }
            ByteRange::Bounded { start, end } => format!("bytes={start}-{}", end - 1),
            ByteRange::From(start) => format!("bytes={start}-"),
            ByteRange::Suffix(n) => format!("bytes=-{n}"),
        };
        let url = self.object_url(&["refs", reference, "objects"], path);
        let req = self.client.http.get(url).header("range", spec);
        let resp = self.client.execute(req).await?;
        match resp.status() {
            StatusCode::PARTIAL_CONTENT => resp.bytes().await.map(Some).map_err(|e| transport(&e)),
            StatusCode::OK => {
                // a server that ignores Range: cut the range out of the whole object
                let all = resp.bytes().await.map_err(|e| transport(&e))?;
                let r = range.resolve(all.len() as u64)?;
                let (a, b) = (
                    usize::try_from(r.start).unwrap_or(usize::MAX),
                    usize::try_from(r.end).unwrap_or(usize::MAX),
                );
                Ok(Some(all.slice(a..b)))
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                let size = resp
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("bytes */"))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                Err(Error::RangeNotSatisfiable { size })
            }
            StatusCode::NOT_FOUND => match problem(resp).await {
                Error::NotFound(d) if d.starts_with("no object at") => Ok(None),
                other => Err(other),
            },
            _ => Err(problem(resp).await),
        }
    }

    async fn stat(&self, reference: &str, path: &str) -> Result<Option<Entry>> {
        let url = self.object_url(&["refs", reference, "stat"], path);
        match self.client.json(Method::GET, url, None).await {
            Ok(v) => parse(v["entry"].clone(), "entry").map(Some),
            Err(Error::NotFound(d)) if d.starts_with("no object at") => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn list(&self, reference: &str, prefix: &str) -> Result<Vec<(String, Entry)>> {
        let q = [("prefix", prefix.to_owned()), ("limit", "10000".to_owned())];
        self.pages(&["refs", reference, "tree"], "entries", &q, usize::MAX)
            .await?
            .iter()
            .map(|e| Ok((str_field(e, "path")?, parse(e["entry"].clone(), "entry")?)))
            .collect()
    }

    async fn list_dir(
        &self,
        reference: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing> {
        let mut url = self.url(&["refs", reference, "tree"]);
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("prefix", prefix)
                .append_pair("delimiter", "/")
                .append_pair("limit", &limit.to_string());
            if let Some(a) = after {
                q.append_pair("after", a);
            }
        }
        let v = self.client.json(Method::GET, url, None).await?;
        let entries = v["entries"]
            .as_array()
            .map_or_else(Vec::new, Clone::clone)
            .iter()
            .map(|e| Ok((str_field(e, "path")?, parse(e["entry"].clone(), "entry")?)))
            .collect::<Result<_>>()?;
        Ok(Listing {
            entries,
            prefixes: parse(v["prefixes"].clone(), "prefixes")?,
            next: v["next"].as_str().map(str::to_owned),
        })
    }

    async fn copy(&self, branch: &str, src: &str, dst: &str, opts: &CopyOptions) -> Result<usize> {
        let body = json!({"from": src, "to": dst, "source_ref": opts.source_ref, "recursive": opts.recursive});
        let v = self
            .call(Method::POST, &["branches", branch, "copy"], Some(body))
            .await?;
        count(&v)
    }

    async fn rename(&self, branch: &str, src: &str, dst: &str, recursive: bool) -> Result<usize> {
        let body = json!({"from": src, "to": dst, "recursive": recursive});
        let v = self
            .call(Method::POST, &["branches", branch, "move"], Some(body))
            .await?;
        count(&v)
    }

    async fn delete_prefix(&self, branch: &str, prefix: &str) -> Result<usize> {
        let mut url = self.url(&["branches", branch, "objects"]);
        url.query_pairs_mut().append_pair("prefix", prefix);
        count(&self.client.json(Method::DELETE, url, None).await?)
    }

    async fn uncommitted(&self, branch: &str) -> Result<Vec<Change>> {
        let v = self
            .call(Method::GET, &["branches", branch, "status"], None)
            .await?;
        v.as_array()
            .map_or_else(|| Ok(Vec::new()), |a| a.iter().map(change_from).collect())
    }

    async fn diff(&self, left: &str, right: &str) -> Result<Vec<Change>> {
        let spec = format!("{left}...{right}");
        let v = self.call(Method::GET, &["compare", &spec], None).await?;
        v.as_array()
            .map_or_else(|| Ok(Vec::new()), |a| a.iter().map(change_from).collect())
    }

    async fn commit(
        &self,
        branch: &str,
        message: &str,
        metadata: BTreeMap<String, String>,
        author: Option<String>,
    ) -> Result<CommitId> {
        self.commit_call(
            &["branches", branch, "commits"],
            json!({"message": message, "metadata": metadata, "author": author}),
        )
        .await
    }

    async fn upload(&self, bytes: Bytes, opts: &ObjectOptions) -> Result<Entry> {
        let req =
            with_object_headers(self.client.http.post(self.url(&["uploads"])), opts).body(bytes);
        let v: Value = self
            .client
            .send(req)
            .await?
            .json()
            .await
            .map_err(|e| transport(&e))?;
        parse(v["entry"].clone(), "entry")
    }

    async fn upload_stream(&self, body: UploadStream, opts: &ObjectOptions) -> Result<Entry> {
        let req = with_object_headers(self.client.http.post(self.url(&["uploads"])), opts)
            .body(reqwest::Body::wrap_stream(body));
        let v: Value = self
            .client
            .send(req)
            .await?
            .json()
            .await
            .map_err(|e| transport(&e))?;
        parse(v["entry"].clone(), "entry")
    }

    async fn commit_changes(
        &self,
        branch: &str,
        changes: BTreeMap<String, Option<Entry>>,
        message: &str,
        metadata: BTreeMap<String, String>,
        author: Option<String>,
    ) -> Result<CommitId> {
        self.commit_call(
            &["branches", branch, "commits"],
            json!({"message": message, "metadata": metadata, "author": author, "changes": changes}),
        )
        .await
    }

    async fn merge(
        &self,
        source: &str,
        dest: &str,
        opts: &MergeOptions,
        author: Option<String>,
    ) -> Result<CommitId> {
        let strategy = match opts.strategy {
            MergeStrategy::Fail => "fail",
            MergeStrategy::SourceWins => "source-wins",
            MergeStrategy::DestWins => "dest-wins",
        };
        self.commit_call(
            &["branches", dest, "merge"],
            json!({"source": source, "strategy": strategy, "message": opts.message, "metadata": opts.metadata, "author": author}),
        )
        .await
    }

    async fn reset(&self, branch: &str, scope: ResetScope) -> Result<()> {
        let body = match scope {
            ResetScope::All => json!({}),
            ResetScope::Prefix(p) => json!({"prefix": p}),
            ResetScope::Path(p) => json!({"path": p}),
        };
        self.call(Method::POST, &["branches", branch, "reset"], Some(body))
            .await
            .map(|_| ())
    }

    async fn reset_hard(&self, branch: &str, to: &str) -> Result<CommitId> {
        let v = self
            .call(
                Method::POST,
                &["branches", branch, "reset"],
                Some(json!({"hard": to})),
            )
            .await?;
        str_field(&v, "commit")?.parse()
    }

    async fn revert(
        &self,
        branch: &str,
        reference: &str,
        parent: Option<usize>,
        author: Option<String>,
    ) -> Result<CommitId> {
        self.commit_call(
            &["branches", branch, "revert"],
            json!({"commit": reference, "parent": parent, "author": author}),
        )
        .await
    }

    async fn protected_branches(&self) -> Result<Vec<String>> {
        let v = self.call(Method::GET, &["settings"], None).await?;
        parse(v["protected_branches"].clone(), "protected_branches")
    }

    async fn set_protected_branches(&self, patterns: Vec<String>) -> Result<()> {
        self.call(
            Method::PUT,
            &["settings"],
            Some(json!({"protected_branches": patterns})),
        )
        .await
        .map(|_| ())
    }

    async fn fsck(&self, opts: &FsckOptions) -> Result<FsckReport> {
        let body = match opts.verify_data {
            DataCheck::None => json!({"verify_data": "none"}),
            DataCheck::All => json!({"verify_data": "all"}),
            DataCheck::Sample(rate) => json!({"verify_data": "sample", "sample_rate": rate}),
        };
        let v = self.call(Method::POST, &["fsck"], Some(body)).await?;
        let n = |k: &str| usize::try_from(v[k].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
        let problems = v["problems"]
            .as_array()
            .map_or_else(Vec::new, Clone::clone)
            .iter()
            .map(|p| {
                let kind = str_field(p, "kind")?;
                Ok(FsckProblem {
                    kind: ProblemKind::parse(&kind).ok_or_else(|| Error::Remote {
                        status: 200,
                        kind: "decode".into(),
                        detail: format!("unknown problem kind {kind}"),
                    })?,
                    key: str_field(p, "key")?,
                    detail: str_field(p, "detail")?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(FsckReport {
            refs: n("refs"),
            commits: n("commits"),
            nodes: n("nodes"),
            staged_records: n("staged_records"),
            data_objects: n("data_objects"),
            data_verified: n("data_verified"),
            problems,
            rescanned: v["rescanned"].as_bool().unwrap_or(false),
        })
    }

    async fn verify_signatures(&self, reference: &str) -> Result<SignatureReport> {
        let v = self
            .call(Method::GET, &["refs", reference, "verify"], None)
            .await?;
        let n = |k: &str| usize::try_from(v[k].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
        let problems = v["problems"]
            .as_array()
            .map_or_else(Vec::new, Clone::clone)
            .iter()
            .map(|p| {
                let kind = match str_field(p, "kind")?.as_str() {
                    "signature-invalid" => "signature-invalid",
                    "commit-unsigned" => "commit-unsigned",
                    other => {
                        return Err(Error::Remote {
                            status: 200,
                            kind: "decode".into(),
                            detail: format!("unknown signature problem {other}"),
                        });
                    }
                };
                Ok(SignatureProblem {
                    commit: str_field(p, "commit")?.parse()?,
                    kind,
                    detail: str_field(p, "detail")?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(SignatureReport {
            commits: n("commits"),
            signed: n("signed"),
            verified: n("verified"),
            trusted_keys: n("trusted_keys"),
            problems,
        })
    }

    async fn gc(&self, opts: GcOptions) -> Result<GcReport> {
        let v = self
            .call(
                Method::POST,
                &["gc"],
                Some(json!({"grace_seconds": opts.grace.as_secs_f64(), "dry_run": opts.dry_run})),
            )
            .await?;
        let n = |k: &str| usize::try_from(v[k].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
        Ok(GcReport {
            roots: n("roots"),
            commits: n("commits"),
            leaves_scanned: n("leaves_scanned"),
            live_data: n("live_data"),
            data_deleted: n("data_deleted"),
            data_bytes_deleted: v["data_bytes_deleted"].as_u64().unwrap_or(0),
            data_kept_young: n("data_kept_young"),
            tokens_deleted: n("tokens_deleted"),
            records_deleted: n("records_deleted"),
            rescans: n("rescans"),
            commits_retired: n("commits_retired"),
            dry_run: v["dry_run"].as_bool().unwrap_or(true),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #220: the cached token is used within the TTL, the file is read again
    /// after it, or at once when asked to (after a `401`).
    #[tokio::test]
    async fn a_token_file_is_cached_for_its_ttl() {
        let dir = std::env::temp_dir().join(format!("ledge-token-ttl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token");
        let cache = TokenFile::new(Duration::from_millis(200));
        std::fs::write(&file, "a\n").unwrap();
        assert_eq!(cache.header(&file, false).await.unwrap(), "Bearer a");
        std::fs::write(&file, "b").unwrap();
        assert_eq!(cache.header(&file, false).await.unwrap(), "Bearer a");
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(cache.header(&file, false).await.unwrap(), "Bearer b");
        std::fs::write(&file, "c").unwrap();
        assert_eq!(cache.header(&file, true).await.unwrap(), "Bearer c");
        assert_eq!(cache.header(&file, false).await.unwrap(), "Bearer c");
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(
            cache.header(&file, true).await,
            Err(Error::Unauthenticated(_))
        ));
    }

    #[test]
    fn invalid_round_trips_the_core_message() {
        for (what, value) in [
            ("path", "/abs"),
            ("path", "a: \"b\" \\ c"),
            ("branch name", "Bad Name"),
            ("scope (`*` or a repository-name glob: [a-z0-9-*?])", "x y"),
            ("path", "tab\there, é"),
        ] {
            let core = Error::Invalid {
                what: what.into(),
                value: value.into(),
            };
            let back = invalid(&core.to_string());
            assert_eq!(back.to_string(), core.to_string(), "{what} {value:?}");
            assert!(
                matches!(&back, Error::Invalid { what: w, value: v } if w == what && v == value),
                "{back:?}"
            );
        }
        // a detail the server wrote itself
        assert_eq!(
            invalid("bad request body").to_string(),
            "invalid argument: \"bad request body\""
        );
    }

    #[test]
    fn commit_from_requires_typed_fields_and_normalizes_same_author() {
        let id = "11".repeat(32);
        let tree = "22".repeat(32);
        let ok = json!({
            "id": id,
            "parents": [],
            "tree": tree,
            "generation": 3,
            "message": "m",
            "committer": "ci",
            "author": "ci",
            "time_ms": 123,
            "metadata": {},
            "signature": null,
        });
        let (_, c) = commit_from(&ok).unwrap();
        assert_eq!(c.format, 1);
        assert_eq!(c.generation, 3);
        assert_eq!(c.time_ms, 123);
        assert_eq!(c.author, None);

        let mut missing_gen = ok.clone();
        missing_gen.as_object_mut().unwrap().remove("generation");
        assert!(commit_from(&missing_gen).is_err());

        let mut missing_time = ok;
        missing_time.as_object_mut().unwrap().remove("time_ms");
        assert!(commit_from(&missing_time).is_err());
    }
}
