//! The [`Repo`] trait over the server's REST API.

use std::collections::BTreeMap;

use async_trait::async_trait;
use bytes::Bytes;
use ledge_rs_core::{
    AheadBehind, ByteRange, ByteStream, Change, Commit, CommitId, CopyOptions, DataCheck, Entry,
    Error, FsckOptions, FsckReport, GcOptions, GcReport, Listing, MergeOptions, MergeStrategy,
    ObjectOptions, Page, Repo, ResetScope, Result, SignatureReport, Tombstone, UploadStream,
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use super::{
    READ_ATTEMPTS, RemoteRepository, byte_stream, etag_is, page_query, with_object_headers,
};
use crate::http::{problem, transport};
use crate::wire::{self, ahead_behind_from, change_from, commit_from, count, parse, str_field};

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

    async fn list_page(
        &self,
        reference: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<(String, Entry)>> {
        let mut url = self.url(&["refs", reference, "tree"]);
        url.query_pairs_mut().append_pair("prefix", prefix);
        page_query(&mut url, after, limit);
        let v = self.client.json(Method::GET, url, None).await?;
        let items = v["entries"]
            .as_array()
            .map_or_default(Clone::clone)
            .iter()
            .map(|e| Ok((str_field(e, "path")?, parse(e["entry"].clone(), "entry")?)))
            .collect::<Result<_>>()?;
        let next = v["next"].as_str().map(str::to_owned);
        Ok(Page { items, next })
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

    async fn ahead_behind(&self, left: &str, right: &str, limit: usize) -> Result<AheadBehind> {
        let mut url = self.url(&["compare", &format!("{left}...{right}"), "counts"]);
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        ahead_behind_from(&self.client.json(Method::GET, url, None).await?)
    }

    async fn diff(&self, left: &str, right: &str) -> Result<Vec<Change>> {
        let mut out = Vec::new();
        let (mut spec, mut after) = (format!("{left}...{right}"), None);
        loop {
            let (page, commits) = self.compare_page(&spec, after.as_deref(), 10_000).await?;
            out.extend(page.items);
            if page.next.is_none() {
                return Ok(out);
            }
            // The next pages compare the same commits, wherever the refs go.
            spec = commits.unwrap_or(spec);
            after = page.next;
        }
    }

    async fn diff_page(
        &self,
        left: &str,
        right: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<Change>> {
        let spec = format!("{left}...{right}");
        Ok(self.compare_page(&spec, after, limit).await?.0)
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

    async fn recovery_window(&self) -> Result<u32> {
        let v = self.call(Method::GET, &["settings"], None).await?;
        parse(v["recovery_window_days"].clone(), "recovery_window_days")
    }

    async fn set_recovery_window(&self, days: u32) -> Result<()> {
        self.call(
            Method::PUT,
            &["settings"],
            Some(json!({"recovery_window_days": days})),
        )
        .await
        .map(|_| ())
    }

    async fn deleted_branches(&self) -> Result<Vec<Tombstone>> {
        let v = self.call(Method::GET, &["deleted-branches"], None).await?;
        parse(v, "deleted branches")
    }

    async fn purge_deleted(&self, id: &str) -> Result<()> {
        self.call(Method::DELETE, &["deleted-branches", id], None)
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
        wire::fsck_report(&v)
    }

    async fn verify_signatures(&self, reference: &str) -> Result<SignatureReport> {
        let v = self
            .call(Method::GET, &["refs", reference, "verify"], None)
            .await?;
        wire::signature_report(&v)
    }

    async fn gc(&self, opts: GcOptions) -> Result<GcReport> {
        let v = self
            .call(
                Method::POST,
                &["gc"],
                Some(json!({"grace_seconds": opts.grace.as_secs_f64(), "dry_run": opts.dry_run})),
            )
            .await?;
        Ok(wire::gc_report(&v))
    }
}
