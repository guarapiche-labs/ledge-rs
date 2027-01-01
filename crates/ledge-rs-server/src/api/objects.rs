//! Objects on a branch or at a ref: reads (with HTTP ranges), writes, deletes,
//! metadata-only copies and moves, and uploads for batch commits.

use super::{
    ApiError, ApiResult, AppState, Arc, Body, BodyLimits, ByteRange, CopyOptions, Deserialize,
    Entry, Error, Extension, HeaderMap, HeaderName, HeaderValue, IntoParams, IntoResponse, Json,
    META_PREFIX, Path, Principal, Query, Response, Role, State, StatusCode, ToSchema, Value,
    created, header, json, need, need_on_branch, object_body, object_not_found, object_options,
    repo_as, upload_result,
};
use crate::compaction::AutoCompactor;

#[utoipa::path(
    put,
    path = "/api/v1/repos/{repo}/branches/{branch}/objects/{path}",
    tag = "branches",
    operation_id = "put_object",
    summary = "Write an object on a branch, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name"), ("path" = String, Path, description = "Object path (may contain `/`)"), ("content-type" = Option<String>, Header, description = "Stored as the object's content type"), ("x-ledge-meta-*" = Option<String>, Header, description = "User metadata: each `x-ledge-meta-<key>` header becomes metadata `<key>`")),
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The object bytes (streamed)"),
    responses((status = 201, description = "Written", body = crate::openapi::PathEntry))
)]
pub(crate) async fn put_object(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, branch, path)): Path<(String, String, String)>,
    Extension(limits): Extension<BodyLimits>,
    Extension(compactor): Extension<Arc<AutoCompactor>>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let r = repo_as(&s, &repo, &p, None).await?;
    let (stream, over) = object_body(body, &headers, limits)?;
    let res = r
        .put_stream(&branch, &path, stream, &object_options(&headers))
        .await;
    let e = upload_result(res, &over, limits)?;
    compactor.record_writes(&s, &repo, &branch, 1);
    Ok(created(json!({"path": path, "entry": e})))
}

#[utoipa::path(
    delete,
    path = "/api/v1/repos/{repo}/branches/{branch}/objects/{path}",
    tag = "branches",
    operation_id = "delete_object",
    summary = "Delete an object on a branch, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name"), ("path" = String, Path, description = "Object path (may contain `/`)")),
    responses((status = 204, description = "Deleted"))
)]
pub(crate) async fn delete_object(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(compactor): Extension<Arc<AutoCompactor>>,
    Path((repo, branch, path)): Path<(String, String, String)>,
) -> ApiResult<StatusCode> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    repo_as(&s, &repo, &p, None)
        .await?
        .delete(&branch, &path)
        .await?;
    compactor.record_writes(&s, &repo, &branch, 1);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct PrefixQuery {
    /// Directory to delete (a trailing `/` is optional; the root is refused).
    prefix: String,
}

#[utoipa::path(
    delete,
    path = "/api/v1/repos/{repo}/branches/{branch}/objects",
    tag = "branches",
    operation_id = "delete_prefix",
    summary = "Delete every object under a directory, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name"), PrefixQuery),
    responses((status = 200, description = "How many paths were deleted (0 if none)", body = crate::openapi::Count))
)]
pub(crate) async fn delete_prefix(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(compactor): Extension<Arc<AutoCompactor>>,
    Path((repo, branch)): Path<(String, String)>,
    Query(q): Query<PrefixQuery>,
) -> ApiResult<Json<Value>> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let n = repo_as(&s, &repo, &p, None)
        .await?
        .delete_prefix(&branch, &q.prefix)
        .await?;
    compactor.record_writes(&s, &repo, &branch, n);
    Ok(Json(json!({"count": n})))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CopyBody {
    /// Source path (a directory with `recursive`).
    from: String,
    /// Destination path (a directory with `recursive`).
    to: String,
    /// Read the source at this ref expression (default: the branch itself).
    source_ref: Option<String>,
    /// Copy every path under `from/` to `to/`.
    #[serde(default)]
    recursive: bool,
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches/{branch}/copy",
    tag = "branches",
    operation_id = "copy",
    summary = "Copy paths without copying bytes, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    request_body = CopyBody,
    responses((status = 200, description = "How many paths were copied", body = crate::openapi::Count))
)]
pub(crate) async fn copy(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(compactor): Extension<Arc<AutoCompactor>>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<CopyBody>,
) -> ApiResult<Json<Value>> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let opts = CopyOptions {
        source_ref: b.source_ref,
        recursive: b.recursive,
    };
    let n = repo_as(&s, &repo, &p, None)
        .await?
        .copy(&branch, &b.from, &b.to, &opts)
        .await?;
    compactor.record_writes(&s, &repo, &branch, n);
    Ok(Json(json!({"count": n})))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveBody {
    /// Source path (a directory with `recursive`).
    from: String,
    /// Destination path (a directory with `recursive`).
    to: String,
    /// Move every path under `from/` to `to/`.
    #[serde(default)]
    recursive: bool,
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/branches/{branch}/move",
    tag = "branches",
    operation_id = "move",
    summary = "Move (rename) paths without copying bytes, uncommitted (`writer`; `maintainer` if protected)",
    params(("repo" = String, Path, description = "Repository name"), ("branch" = String, Path, description = "Branch name")),
    request_body = MoveBody,
    responses((status = 200, description = "How many paths were moved", body = crate::openapi::Count))
)]
pub(crate) async fn move_paths(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(compactor): Extension<Arc<AutoCompactor>>,
    Path((repo, branch)): Path<(String, String)>,
    Json(b): Json<MoveBody>,
) -> ApiResult<Json<Value>> {
    need_on_branch(&s, &p, &repo, &branch).await?;
    let n = repo_as(&s, &repo, &p, None)
        .await?
        .rename(&branch, &b.from, &b.to, b.recursive)
        .await?;
    compactor.record_writes(&s, &repo, &branch, n);
    Ok(Json(json!({"count": n})))
}

fn entry_headers(e: &Entry) -> HeaderMap {
    let mut h = HeaderMap::new();
    let ct = e
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    if let Ok(v) = HeaderValue::from_str(ct) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(e.size));
    if let Ok(v) = HeaderValue::from_str(&format!("\"{}\"", e.checksum)) {
        h.insert(header::ETAG, v);
    }
    for (k, v) in &e.metadata {
        if let (Ok(name), Ok(val)) = (
            HeaderName::try_from(format!("{META_PREFIX}{}", k.to_ascii_lowercase())),
            HeaderValue::from_str(v),
        ) {
            h.insert(name, val);
        }
    }
    h
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/refs/{reference}/objects/{path}",
    tag = "history",
    operation_id = "get_object",
    summary = "Read an object, or a byte range of it (`reader`)",
    params(
        ("repo" = String, Path, description = "Repository name"),
        ("reference" = String, Path, description = "Ref expression: branch, tag, commit id or unique prefix, `main~2`, `main^2`"),
        ("path" = String, Path, description = "Object path (may contain `/`)"),
        ("range" = Option<String>, Header, description = "One byte range (RFC 9110): `bytes=a-b`, `bytes=a-` or `bytes=-n`. Several ranges, or a malformed header, are ignored (the whole object is returned)"),
        ("if-range" = Option<String>, Header, description = "Apply `Range` only if the object's `ETag` still matches"),
    ),
    responses(
        (status = 200, description = "The bytes, with `Content-Type`, `ETag` (checksum), `Accept-Ranges: bytes` and `x-ledge-meta-*` headers", body = Vec<u8>, content_type = "application/octet-stream"),
        (status = 206, description = "The requested byte range, with `Content-Range`", body = Vec<u8>, content_type = "application/octet-stream"),
        (status = 416, description = "The range starts at or past the end of the object (`range-not-satisfiable`; `Content-Range: bytes */<size>`)", body = crate::openapi::Problem, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn get_object(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, reference, path)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Reader).await?;
    let r = s.catalog.get(&repo).await?;
    let range = headers.get(header::RANGE).and_then(parse_range);
    let Some(range) = range else {
        let (entry, stream) = r
            .read_stream(&reference, &path)
            .await?
            .ok_or_else(|| object_not_found(&reference, &path))?;
        let mut h = entry_headers(&entry);
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        return Ok((h, Body::from_stream(stream)).into_response());
    };
    // If-Range: serve the range only if the object is still the one the
    // client saw; otherwise the whole (new) object.
    if let Some(want) = headers.get(header::IF_RANGE) {
        let current = r
            .stat(&reference, &path)
            .await?
            .ok_or_else(|| object_not_found(&reference, &path))?;
        if want.as_bytes() != format!("\"{}\"", current.checksum).as_bytes() {
            let (entry, stream) = r
                .read_stream(&reference, &path)
                .await?
                .ok_or_else(|| object_not_found(&reference, &path))?;
            let mut h = entry_headers(&entry);
            h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            return Ok((h, Body::from_stream(stream)).into_response());
        }
    }
    let (entry, got, stream) = match r.read_range(&reference, &path, range).await {
        Ok(Some(x)) => x,
        Ok(None) => return Err(object_not_found(&reference, &path)),
        Err(e @ Error::RangeNotSatisfiable { size }) => {
            let mut resp = ApiError::from(e).into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{size}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return Ok(resp);
        }
        Err(e) => return Err(e.into()),
    };
    let mut h = entry_headers(&entry);
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from(got.end - got.start),
    );
    if let Ok(v) = HeaderValue::from_str(&format!(
        "bytes {}-{}/{}",
        got.start,
        got.end - 1,
        entry.size
    )) {
        h.insert(header::CONTENT_RANGE, v);
    }
    Ok((StatusCode::PARTIAL_CONTENT, h, Body::from_stream(stream)).into_response())
}

/// One byte range from a `Range` header (RFC 9110), end exclusive. `None`
/// for anything else (several ranges, other units, malformed): the server
/// then returns the whole object, as RFC 9110 allows.
fn parse_range(v: &HeaderValue) -> Option<ByteRange> {
    let spec = v.to_str().ok()?.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    match (a.is_empty(), b.is_empty()) {
        (true, false) => Some(ByteRange::Suffix(b.parse().ok()?)),
        (false, true) => Some(ByteRange::From(a.parse().ok()?)),
        (false, false) => {
            let (start, last): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
            (last >= start).then(|| ByteRange::Bounded {
                start,
                end: last.saturating_add(1),
            })
        }
        (true, true) => None,
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/refs/{reference}/stat/{path}",
    tag = "history",
    operation_id = "stat",
    summary = "An object's entry, without the bytes (`reader`)",
    params(("repo" = String, Path, description = "Repository name"), ("reference" = String, Path, description = "Ref expression: branch, tag, commit id or unique prefix, `main~2`, `main^2`"), ("path" = String, Path, description = "Object path (may contain `/`)")),
    responses((status = 200, description = "The entry", body = crate::openapi::PathEntry))
)]
pub(crate) async fn stat(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((repo, reference, path)): Path<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    need(&s, &p, &repo, Role::Reader).await?;
    let e = s
        .catalog
        .get(&repo)
        .await?
        .stat(&reference, &path)
        .await?
        .ok_or_else(|| object_not_found(&reference, &path))?;
    Ok(Json(json!({"path": path, "entry": e})))
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/uploads",
    tag = "branches",
    operation_id = "upload",
    summary = "Upload bytes for a later commit with `changes` (`writer`)",
    params(("repo" = String, Path, description = "Repository name"), ("content-type" = Option<String>, Header, description = "Stored as the object's content type"), ("x-ledge-meta-*" = Option<String>, Header, description = "User metadata: each `x-ledge-meta-<key>` header becomes metadata `<key>`")),
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The object bytes (streamed)"),
    responses((status = 201, description = "The entry to reference in `changes`", body = crate::openapi::Uploaded))
)]
pub(crate) async fn upload(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(repo): Path<String>,
    Extension(limits): Extension<BodyLimits>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Writer).await?;
    let r = s.catalog.get(&repo).await?;
    let (stream, over) = object_body(body, &headers, limits)?;
    let res = r.upload_stream(stream, &object_options(&headers)).await;
    let e = upload_result(res, &over, limits)?;
    Ok(created(json!({"entry": e})))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocationsBody {
    /// Repository-relative paths to locate (1 to 1,000 per request).
    paths: Vec<String>,
    /// Return plain bucket URIs (`s3://…` / `az://…`) instead of presigned
    /// URLs. Refused with `409 direct-reads-unavailable` unless enabled on
    /// the server (`LEDGE_DIRECT_READS_ALLOW_PLAIN=true`).
    #[serde(default)]
    plain: bool,
}

#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/refs/{reference}/locations",
    tag = "history",
    operation_id = "locations",
    summary = "Direct-read URLs for up to 1,000 data objects (`reader`; design 0028)",
    params(
        ("repo" = String, Path, description = "Repository name"),
        ("reference" = String, Path, description = "Ref expression: branch, tag, commit id or unique prefix, `main~2`, `main^2`"),
    ),
    request_body = LocationsBody,
    responses(
        (status = 200, description = "Presigned GET URLs (or opt-in plain bucket URIs) for the resolved objects; `Cache-Control: no-store`", body = crate::openapi::LocationsResponse),
    )
)]
pub(crate) async fn locations(
    State(s): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Extension(direct): Extension<Arc<crate::direct_reads::DirectReads>>,
    Path((repo, reference)): Path<(String, String)>,
    Json(b): Json<LocationsBody>,
) -> ApiResult<Response> {
    need(&s, &p, &repo, Role::Reader).await?;
    let max = crate::direct_reads::MAX_PATHS_PER_REQUEST;
    if b.paths.is_empty() || b.paths.len() > max {
        return Err(ApiError::invalid(format!(
            "paths must contain between 1 and {max} entries"
        )));
    }
    direct.check_mode(b.plain)?;
    let r = s.catalog.get(&repo).await?;
    let (commit, entries, missing) = r.resolve_entries(&reference, &b.paths).await?;
    let mut store_paths = Vec::with_capacity(entries.len());
    for (_, entry) in &entries {
        store_paths.push(r.data_object_path(entry)?);
    }
    let (expires_at, urls) = direct.locate(&store_paths, b.plain).await?;
    let mut files = Vec::with_capacity(entries.len());
    for ((path, entry), url) in entries.into_iter().zip(urls) {
        files.push(json!({
            "path": path,
            "size": entry.size,
            "checksum": entry.checksum,
            "url": url,
        }));
    }
    if !files.is_empty() {
        metrics::counter!("ledge_direct_read_urls_total", "repo" => repo.clone())
            .increment(files.len() as u64);
    }
    let max_paths = s.catalog.audit_max_paths();
    let audit_paths: Vec<String> = files
        .iter()
        .take(max_paths)
        .filter_map(|f| f["path"].as_str().map(str::to_owned))
        .collect();
    let file_count = files.len();
    let mut resp = (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "commit": commit.to_string(),
            "expires_at": expires_at,
            "files": files,
            "missing": missing,
        })),
    )
        .into_response();
    resp = crate::audit::with_direct_read_notice(
        resp,
        crate::audit::DirectReadNotice {
            reference,
            commit: commit.to_string(),
            files: file_count,
            paths: audit_paths,
            plain: b.plain,
        },
    );
    Ok(resp)
}
