//! Transparent direct reads from object storage for [`RemoteRepository`]
//! (design 0028, #42).

use bytes::Bytes;
use futures::TryStreamExt as _;
use ledge_rs_core::{ByteRange, ByteStream, CommitId, Entry, Error, Repo as _, Result};
use reqwest::header::{DATE, HeaderValue};
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};

use super::{RemoteRepository, byte_stream, etag_is};
use crate::direct::{
    DIRECT_MIN_BYTES, DirectReadMode, LocatedFile, Locations, bucket_status_err,
    bucket_transport_err, collect_verified, verify_blake3_stream,
};
use crate::http::transport;
use crate::wire::{parse, str_field};

/// Resolved direct-read target for one object.
struct Target {
    url: String,
    checksum: String,
    commit: CommitId,
    from_cache: bool,
}

pub(crate) enum DirectOutcome<T> {
    Done(T),
    Fallback,
}

/// Format a `Range` header value for `range` (`None` if empty bounded range).
pub(crate) fn range_spec(range: ByteRange) -> Result<String> {
    match range {
        ByteRange::Bounded { start, end } if end <= start => {
            range.resolve(u64::MAX)?;
            unreachable!("resolve rejects end <= start")
        }
        ByteRange::Bounded { start, end } => Ok(format!("bytes={start}-{}", end - 1)),
        ByteRange::From(start) => Ok(format!("bytes={start}-")),
        ByteRange::Suffix(n) => Ok(format!("bytes=-{n}")),
    }
}

fn range_not_satisfiable(resp: &Response) -> Error {
    let size = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes */"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    Error::RangeNotSatisfiable { size }
}

fn is_direct_unavailable(e: &Error) -> bool {
    matches!(
        e,
        Error::Remote {
            status: 409,
            kind,
            ..
        } if kind == "direct-reads-unavailable"
    )
}

fn parse_commit_ref(reference: &str) -> Option<CommitId> {
    (reference.len() == 64)
        .then(|| reference.parse::<CommitId>().ok())
        .flatten()
}

fn parse_locations(v: &Value) -> Result<Locations> {
    let commit: CommitId = str_field(v, "commit")?.parse()?;
    let expires_at_ms = v["expires_at"].as_i64();
    let files = v["files"]
        .as_array()
        .ok_or_else(|| Error::Remote {
            status: 200,
            kind: "decode".into(),
            detail: "missing field files".into(),
        })?
        .iter()
        .map(|f| {
            let size = f["size"].as_u64().ok_or_else(|| Error::Remote {
                status: 200,
                kind: "decode".into(),
                detail: "missing field size".into(),
            })?;
            Ok(LocatedFile {
                path: str_field(f, "path")?,
                size,
                checksum: str_field(f, "checksum")?,
                url: str_field(f, "url")?,
            })
        })
        .collect::<Result<_>>()?;
    let missing = parse(v["missing"].clone(), "missing")?;
    Ok(Locations {
        commit,
        expires_at_ms,
        files,
        missing,
    })
}

impl RemoteRepository {
    /// Call `POST /api/v1/repos/{repo}/refs/{reference}/locations` and return
    /// both the decoded response and the HTTP `Date` header (for clock-skew-safe
    /// caching).
    pub(crate) async fn locations_raw(
        &self,
        reference: &str,
        paths: &[&str],
        plain: bool,
    ) -> Result<(Locations, Option<HeaderValue>)> {
        let url = self.url(&["refs", reference, "locations"]);
        let req = self
            .client
            .http
            .request(Method::POST, url)
            .json(&json!({"paths": paths, "plain": plain}));
        let resp = self.client.send(req).await?;
        let date = resp.headers().get(DATE).cloned();
        let v: Value = resp.json().await.map_err(|e| transport(&e))?;
        let loc = parse_locations(&v)?;
        if !plain
            && let Some(commit) = parse_commit_ref(reference)
            && let Some(expires_at_ms) = loc.expires_at_ms
        {
            for file in &loc.files {
                self.client.direct.cache_url(
                    &self.name,
                    commit,
                    file,
                    expires_at_ms,
                    date.as_ref(),
                );
            }
        }
        Ok((loc, date))
    }

    /// Ask the server for direct-read URLs for up to 1,000 paths at `reference`.
    ///
    /// Pass `plain = true` only when explicitly opting in to raw bucket URIs
    /// (`s3://…` / `az://…`) on a server configured with
    /// `LEDGE_DIRECT_READS_ALLOW_PLAIN=true`.
    pub async fn locations(
        &self,
        reference: &str,
        paths: &[&str],
        plain: bool,
    ) -> Result<Locations> {
        Ok(self.locations_raw(reference, paths, plain).await?.0)
    }

    /// Resolve a target for internal direct reads (always presigned, never `plain`).
    async fn locate_one(
        &self,
        reference: &str,
        path: &str,
        min_size: u64,
        allow_cache: bool,
    ) -> Result<DirectOutcome<Option<Target>>> {
        let pinned_commit = parse_commit_ref(reference);
        if allow_cache
            && let Some(commit) = pinned_commit
            && let Some(c) = self.client.direct.cached(&self.name, commit, path)
        {
            if c.size < min_size {
                return Ok(DirectOutcome::Fallback);
            }
            return Ok(DirectOutcome::Done(Some(Target {
                url: c.url,
                checksum: c.checksum,
                commit,
                from_cache: true,
            })));
        }
        let loc = match self.locations_raw(reference, &[path], false).await {
            Ok((loc, _)) => loc,
            Err(e)
                if self.client.direct.mode == DirectReadMode::Auto && is_direct_unavailable(&e) =>
            {
                self.client
                    .direct
                    .enter_fallback("direct-reads-unavailable");
                return Ok(DirectOutcome::Fallback);
            }
            Err(e) => return Err(e),
        };
        if loc.missing.iter().any(|m| m == path) {
            return Ok(DirectOutcome::Done(None));
        }
        let Some(file) = loc.files.into_iter().next() else {
            return Ok(DirectOutcome::Done(None));
        };
        if file.size < min_size {
            return Ok(DirectOutcome::Fallback);
        }
        Ok(DirectOutcome::Done(Some(Target {
            url: file.url,
            checksum: file.checksum,
            commit: loc.commit,
            from_cache: false,
        })))
    }

    /// Issue a plain unauthenticated `GET` to a presigned bucket URL.
    async fn bucket_get(
        &self,
        url: &str,
        range_header: Option<&str>,
    ) -> std::result::Result<Response, reqwest::Error> {
        let mut req = self.client.http.get(url);
        if let Some(spec) = range_header {
            req = req.header("range", spec);
        }
        req.send().await
    }

    /// Re-query the server after a bucket `404` (Guardrail #2):
    /// - for a mutable ref (not a full commit id), check whether the path was
    ///   deleted (`Ok(None)`) or overwritten with a new object (return `Some(new_target)`);
    /// - otherwise probe the server's `GET /objects` so a retired commit yields
    ///   `Error::CommitCollected` (`410`).
    async fn handle_bucket_404(
        &self,
        reference: &str,
        path: &str,
        target: &Target,
    ) -> Result<Bucket404> {
        let pinned_commit = parse_commit_ref(reference);
        if let Some(commit) = pinned_commit {
            self.client.direct.evict(&self.name, commit, path);
        } else {
            // Mutable ref: check if the object was removed or replaced.
            let loc = self.locations_raw(reference, &[path], false).await?.0;
            if loc.missing.iter().any(|m| m == path) {
                return Ok(Bucket404::Missing);
            }
            if let Some(file) = loc.files.into_iter().next()
                && (file.checksum != target.checksum || file.url != target.url)
            {
                return Ok(Bucket404::Retry(Target {
                    url: file.url,
                    checksum: file.checksum,
                    commit: loc.commit,
                    from_cache: false,
                }));
            }
        }
        // Commit ref or unchanged entry pointing at missing bytes: ask the
        // server so a GC-collected commit returns `Error::CommitCollected`.
        match self.object_get(reference, path, &[]).await {
            Ok(Some(resp)) => Ok(Bucket404::ServerResponse(resp)),
            Ok(None) => Ok(Bucket404::Missing),
            Err(e) => Err(e),
        }
    }

    /// Fetch a target with retries for cached `403` and mutable-ref `404`.
    ///
    /// When `expected_checksum` is `Some` (used by `read_stream` / `read_range`),
    /// a mutable-ref retry whose checksum differs from `expected_checksum`
    /// returns `DirectOutcome::Fallback` immediately so the caller re-`stat`s
    /// and never pairs stale entry metadata with newer bytes (or a stale range).
    async fn fetch_target(
        &self,
        reference: &str,
        path: &str,
        mut target: Target,
        range_header: Option<&str>,
        expected_checksum: Option<&str>,
    ) -> Result<DirectOutcome<FetchResult>> {
        let mut refreshed_403 = false;
        let mut retried_404 = false;
        loop {
            let resp = match self.bucket_get(&target.url, range_header).await {
                Ok(r) => r,
                Err(e) => {
                    let sanitized = bucket_transport_err(e);
                    if self.client.direct.mode == DirectReadMode::Auto {
                        self.client.direct.enter_fallback(&sanitized.to_string());
                        return Ok(DirectOutcome::Fallback);
                    }
                    return Err(sanitized);
                }
            };
            match resp.status() {
                StatusCode::OK | StatusCode::PARTIAL_CONTENT => {
                    return Ok(DirectOutcome::Done(FetchResult::Bucket { resp, target }));
                }
                StatusCode::RANGE_NOT_SATISFIABLE => {
                    return Err(range_not_satisfiable(&resp));
                }
                StatusCode::FORBIDDEN => {
                    if target.from_cache && !refreshed_403 {
                        refreshed_403 = true;
                        self.client.direct.evict(&self.name, target.commit, path);
                        match self.locate_one(reference, path, 0, false).await? {
                            DirectOutcome::Done(Some(fresh)) => {
                                if expected_checksum.is_some_and(|want| want != fresh.checksum) {
                                    return Ok(DirectOutcome::Fallback);
                                }
                                target = fresh;
                                continue;
                            }
                            DirectOutcome::Done(None) => {
                                return Ok(DirectOutcome::Done(FetchResult::Missing));
                            }
                            DirectOutcome::Fallback => return Ok(DirectOutcome::Fallback),
                        }
                    }
                    if self.client.direct.mode == DirectReadMode::Auto {
                        self.client.direct.enter_fallback("bucket returned 403");
                        return Ok(DirectOutcome::Fallback);
                    }
                    return Err(bucket_status_err(
                        StatusCode::FORBIDDEN,
                        "bucket rejected signed URL with 403",
                    ));
                }
                StatusCode::NOT_FOUND => {
                    match self.handle_bucket_404(reference, path, &target).await? {
                        Bucket404::Missing => return Ok(DirectOutcome::Done(FetchResult::Missing)),
                        Bucket404::Retry(new_target) if !retried_404 => {
                            if expected_checksum.is_some_and(|want| want != new_target.checksum) {
                                return Ok(DirectOutcome::Fallback);
                            }
                            retried_404 = true;
                            target = new_target;
                        }
                        Bucket404::Retry(_) => return Ok(DirectOutcome::Fallback),
                        Bucket404::ServerResponse(resp) => {
                            return Ok(DirectOutcome::Done(FetchResult::Server(resp)));
                        }
                    }
                }
                status => {
                    return Err(bucket_status_err(
                        status,
                        &format!("bucket returned HTTP {}", status.as_u16()),
                    ));
                }
            }
        }
    }

    pub(crate) fn direct_active(&self) -> bool {
        self.client.direct.mode != DirectReadMode::Never && !self.client.direct.in_fallback()
    }

    fn min_direct_size(&self) -> u64 {
        match self.client.direct.mode {
            DirectReadMode::Always => 0,
            DirectReadMode::Auto => DIRECT_MIN_BYTES,
            DirectReadMode::Never => u64::MAX,
        }
    }

    /// Resolve a target for `get` / `get_range`:
    /// - In `Auto`, reuse a cached commit-id URL (`size >= DIRECT_MIN_BYTES`)
    ///   with zero server round trips; on a miss, `stat` first so `< 1 MiB`
    ///   objects never trigger `POST .../locations`, URL signing, or a
    ///   spurious `409` fallback.
    /// - In `Always`, skip `stat` and call `locate_one` directly.
    async fn resolve_direct_target(
        &self,
        reference: &str,
        path: &str,
    ) -> Result<DirectOutcome<Option<Target>>> {
        if self.client.direct.mode == DirectReadMode::Auto {
            if let Some(commit) = parse_commit_ref(reference)
                && let Some(c) = self.client.direct.cached(&self.name, commit, path)
            {
                if c.size < DIRECT_MIN_BYTES {
                    return Ok(DirectOutcome::Fallback);
                }
                return Ok(DirectOutcome::Done(Some(Target {
                    url: c.url,
                    checksum: c.checksum,
                    commit,
                    from_cache: true,
                })));
            }
            let Some(entry) = self.stat(reference, path).await? else {
                return Ok(DirectOutcome::Done(None));
            };
            if entry.size < DIRECT_MIN_BYTES {
                return Ok(DirectOutcome::Fallback);
            }
            return self.locate_one(reference, path, 0, false).await;
        }
        self.locate_one(reference, path, 0, true).await
    }

    /// Direct whole-object read for `Repo::get` (verifies BLAKE3).
    pub(crate) async fn direct_get(
        &self,
        reference: &str,
        path: &str,
    ) -> Result<DirectOutcome<Option<Bytes>>> {
        let target = match self.resolve_direct_target(reference, path).await? {
            DirectOutcome::Done(Some(t)) => t,
            DirectOutcome::Done(None) => return Ok(DirectOutcome::Done(None)),
            DirectOutcome::Fallback => return Ok(DirectOutcome::Fallback),
        };
        match self
            .fetch_target(reference, path, target, None, None)
            .await?
        {
            DirectOutcome::Fallback => Ok(DirectOutcome::Fallback),
            DirectOutcome::Done(FetchResult::Missing) => Ok(DirectOutcome::Done(None)),
            DirectOutcome::Done(FetchResult::Server(resp)) => {
                let bytes = resp.bytes().await.map_err(|e| transport(&e))?;
                Ok(DirectOutcome::Done(Some(bytes)))
            }
            DirectOutcome::Done(FetchResult::Bucket { resp, target }) => {
                let stream = resp.bytes_stream().map_err(bucket_transport_err);
                let bytes = collect_verified(Box::pin(stream), &target.checksum, path).await?;
                Ok(DirectOutcome::Done(Some(bytes)))
            }
        }
    }

    /// Direct streaming read for `Repo::read_stream` (streaming BLAKE3).
    pub(crate) async fn direct_read_stream(
        &self,
        reference: &str,
        path: &str,
        entry: &Entry,
    ) -> Result<DirectOutcome<Option<ByteStream>>> {
        let min_size = self.min_direct_size();
        if entry.size < min_size {
            return Ok(DirectOutcome::Fallback);
        }
        let target = match self.locate_one(reference, path, min_size, true).await? {
            DirectOutcome::Done(Some(t)) => t,
            DirectOutcome::Done(None) => return Ok(DirectOutcome::Done(None)),
            DirectOutcome::Fallback => return Ok(DirectOutcome::Fallback),
        };
        if target.checksum != entry.checksum {
            // The mutable ref moved between `stat` and `locations`; let the
            // caller re-stat so returned metadata and bytes match.
            return Ok(DirectOutcome::Fallback);
        }
        match self
            .fetch_target(reference, path, target, None, Some(&entry.checksum))
            .await?
        {
            DirectOutcome::Fallback => Ok(DirectOutcome::Fallback),
            DirectOutcome::Done(FetchResult::Missing) => Ok(DirectOutcome::Done(None)),
            DirectOutcome::Done(FetchResult::Server(resp)) => {
                if !etag_is(&resp, entry) {
                    return Ok(DirectOutcome::Fallback);
                }
                Ok(DirectOutcome::Done(Some(byte_stream(resp))))
            }
            DirectOutcome::Done(FetchResult::Bucket { resp, target }) => {
                let raw: ByteStream = Box::pin(resp.bytes_stream().map_err(bucket_transport_err));
                Ok(DirectOutcome::Done(Some(verify_blake3_stream(
                    raw,
                    target.checksum,
                    path.to_owned(),
                ))))
            }
        }
    }

    /// Direct ranged read for `Repo::get_range`.
    pub(crate) async fn direct_get_range(
        &self,
        reference: &str,
        path: &str,
        range: ByteRange,
    ) -> Result<DirectOutcome<Option<Bytes>>> {
        let spec = range_spec(range)?;
        let target = match self.resolve_direct_target(reference, path).await? {
            DirectOutcome::Done(Some(t)) => t,
            DirectOutcome::Done(None) => return Ok(DirectOutcome::Done(None)),
            DirectOutcome::Fallback => return Ok(DirectOutcome::Fallback),
        };
        match self
            .fetch_target(reference, path, target, Some(&spec), None)
            .await?
        {
            DirectOutcome::Done(FetchResult::Missing) => Ok(DirectOutcome::Done(None)),
            DirectOutcome::Fallback | DirectOutcome::Done(FetchResult::Server(_)) => {
                Ok(DirectOutcome::Fallback)
            }
            DirectOutcome::Done(FetchResult::Bucket { resp, .. }) => {
                if resp.status() == StatusCode::PARTIAL_CONTENT {
                    let bytes = resp.bytes().await.map_err(bucket_transport_err)?;
                    Ok(DirectOutcome::Done(Some(bytes)))
                } else {
                    let all = resp.bytes().await.map_err(bucket_transport_err)?;
                    let r = range.resolve(all.len() as u64)?;
                    let (a, b) = (
                        usize::try_from(r.start).unwrap_or(usize::MAX),
                        usize::try_from(r.end).unwrap_or(usize::MAX),
                    );
                    Ok(DirectOutcome::Done(Some(all.slice(a..b))))
                }
            }
        }
    }

    /// Direct streaming ranged read for `Repo::read_range`.
    pub(crate) async fn direct_read_range(
        &self,
        reference: &str,
        path: &str,
        entry: &Entry,
        r: std::ops::Range<u64>,
    ) -> Result<DirectOutcome<Option<ByteStream>>> {
        let min_size = self.min_direct_size();
        if entry.size < min_size {
            return Ok(DirectOutcome::Fallback);
        }
        let target = match self.locate_one(reference, path, min_size, true).await? {
            DirectOutcome::Done(Some(t)) => t,
            DirectOutcome::Done(None) => return Ok(DirectOutcome::Done(None)),
            DirectOutcome::Fallback => return Ok(DirectOutcome::Fallback),
        };
        if target.checksum != entry.checksum {
            return Ok(DirectOutcome::Fallback);
        }
        let spec = format!("bytes={}-{}", r.start, r.end - 1);
        match self
            .fetch_target(reference, path, target, Some(&spec), Some(&entry.checksum))
            .await?
        {
            DirectOutcome::Done(FetchResult::Missing) => Ok(DirectOutcome::Done(None)),
            DirectOutcome::Fallback | DirectOutcome::Done(FetchResult::Server(_)) => {
                Ok(DirectOutcome::Fallback)
            }
            DirectOutcome::Done(FetchResult::Bucket { resp, .. }) => {
                if resp.status() == StatusCode::PARTIAL_CONTENT {
                    let raw: ByteStream =
                        Box::pin(resp.bytes_stream().map_err(bucket_transport_err));
                    Ok(DirectOutcome::Done(Some(raw)))
                } else {
                    // Bucket ignored Range: slice the whole body down to `r`.
                    let all = resp.bytes().await.map_err(bucket_transport_err)?;
                    let (a, b) = (
                        usize::try_from(r.start).unwrap_or(usize::MAX),
                        usize::try_from(r.end).unwrap_or(usize::MAX),
                    );
                    let sliced = all.slice(a.min(all.len())..b.min(all.len()));
                    let stream: ByteStream =
                        Box::pin(futures::stream::once(async move { Ok(sliced) }));
                    Ok(DirectOutcome::Done(Some(stream)))
                }
            }
        }
    }
}

enum Bucket404 {
    Missing,
    Retry(Target),
    ServerResponse(Response),
}

enum FetchResult {
    Missing,
    Bucket { resp: Response, target: Target },
    Server(Response),
}
