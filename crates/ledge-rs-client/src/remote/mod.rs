//! [`RemoteRepository`]: one repository on a ledge-server, through the [`Repo`](ledge_rs_core::Repo) trait.

use ledge_rs_core::{ByteStream, Change, CommitId, Entry, Error, ObjectOptions, Page, Result};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use serde_json::Value;

use crate::client::Client;
use crate::http::{problem, transport};
use crate::wire::{change_from, commit_from};

mod direct;
mod repo;

/// How often a streaming read retries when the object changes between its
/// `stat` and its `GET`.
pub(crate) const READ_ATTEMPTS: usize = 3;

/// Whether a `GET` response carries the bytes of `entry` (`ETag` = checksum).
pub(crate) fn etag_is(resp: &Response, entry: &Entry) -> bool {
    resp.headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_matches('"') == entry.checksum)
}

pub(crate) fn byte_stream(resp: Response) -> ByteStream {
    use futures::{StreamExt as _, TryStreamExt as _};
    resp.bytes_stream().map_err(|e| transport(&e)).boxed()
}

pub(crate) fn with_object_headers(mut req: RequestBuilder, opts: &ObjectOptions) -> RequestBuilder {
    if let Some(ct) = &opts.content_type {
        req = req.header("content-type", ct);
    }
    for (k, v) in &opts.metadata {
        req = req.header(format!("x-ledge-meta-{k}"), v);
    }
    req
}

/// A repository served by `ledge-server`.
#[derive(Clone, Debug)]
pub struct RemoteRepository {
    pub(crate) client: Client,
    pub(crate) name: String,
    pub(crate) default_branch: String,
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

    /// One page of `compare/{spec}`, and the same comparison as
    /// `<commit>...<commit>`.
    async fn compare_page(
        &self,
        spec: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Page<Change>, Option<String>)> {
        let mut url = self.url(&["compare", spec]);
        page_query(&mut url, after, limit);
        let v = self.client.json(Method::GET, url, None).await?;
        let changes = |v: &Value| -> Result<Vec<Change>> {
            v.as_array()
                .map_or_else(|| Ok(Vec::new()), |a| a.iter().map(change_from).collect())
        };
        // A server before 0.2.0 ignores the query and sends every change. They
        // are one page then, whatever `limit` says: cut into pages, a stream
        // would fetch all of them again for each.
        if v.is_array() {
            let mut items = changes(&v)?;
            items.retain(|c| after.is_none_or(|a| c.path.as_str() > a));
            return Ok((Page { items, next: None }, None));
        }
        let commits = v["base"].as_str().zip(v["head"].as_str());
        let page = Page {
            items: changes(&v["changes"])?,
            next: v["next"].as_str().map(str::to_owned),
        };
        Ok((page, commits.map(|(b, h)| format!("{b}...{h}"))))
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

/// Add `limit` and `after` to a listing's URL.
pub(crate) fn page_query(url: &mut Url, after: Option<&str>, limit: usize) {
    let mut q = url.query_pairs_mut();
    q.append_pair("limit", &limit.to_string());
    if let Some(a) = after {
        q.append_pair("after", a);
    }
}
