//! Direct-read locations (`Repository.locations`, design 0028) and Parquet
//! target discovery for `scan_parquet` / `scan_duckdb` (#412).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ledge_rs_core::{self as core, Repo};
use object_store::signer::Method;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};

use super::{EmbeddedDirect, RepoBackend, Repository};
use crate::errors::{LedgeError, to_py};
use crate::records::{self, LocatedItem};
use crate::{block, runtime};

/// Server limit for `POST /api/v1/repos/{repo}/refs/{ref}/locations` (design 0028).
const MAX_PATHS_PER_REQUEST: usize = 1000;
/// Default lifetime for presigned URLs issued by embedded cloud repositories.
const EMBEDDED_TTL: Duration = Duration::from_mins(15);

type LocatedResult = (String, Option<i64>, Vec<LocatedItem>, Vec<String>);

async fn remote_locations(
    repo: std::sync::Arc<ledge_rs_client::RemoteRepository>,
    reference: String,
    paths: Vec<String>,
    plain: bool,
) -> core::Result<LocatedResult> {
    if paths.is_empty() {
        let c = repo.resolve(&reference).await?;
        return Ok((c.to_string(), None, Vec::new(), Vec::new()));
    }
    let mut commit: Option<core::CommitId> = None;
    let mut expires_at_ms: Option<i64> = None;
    let mut files = Vec::new();
    let mut missing = Vec::new();
    for chunk in paths.chunks(MAX_PATHS_PER_REQUEST) {
        let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
        let loc = repo.locations(&reference, &refs, plain).await?;
        match commit {
            None => commit = Some(loc.commit),
            Some(prev) if prev != loc.commit => {
                return Err(core::Error::ConcurrentUpdate(reference));
            }
            Some(_) => {}
        }
        if let Some(exp) = loc.expires_at_ms {
            expires_at_ms = Some(expires_at_ms.map_or(exp, |e| e.min(exp)));
        }
        for f in loc.files {
            files.push(LocatedItem {
                path: f.path,
                size: f.size,
                checksum: f.checksum,
                url: f.url,
            });
        }
        missing.extend(loc.missing);
    }
    Ok((
        commit.expect("non-empty paths").to_string(),
        expires_at_ms,
        files,
        missing,
    ))
}

async fn cloud_locations(
    repo: std::sync::Arc<core::Repository>,
    signer: std::sync::Arc<dyn object_store::signer::Signer>,
    plain_base: String,
    reference: String,
    paths: Vec<String>,
    plain: bool,
) -> PyResult<LocatedResult> {
    let (commit, entries, missing) = repo
        .resolve_entries(&reference, &paths)
        .await
        .map_err(to_py)?;
    let mut store_paths = Vec::with_capacity(entries.len());
    for (_, entry) in &entries {
        store_paths.push(repo.data_object_path(entry).map_err(to_py)?);
    }
    let (expires_at_ms, urls) = if plain {
        let base = plain_base.trim_end_matches('/');
        let urls: Vec<String> = store_paths
            .iter()
            .map(|p| format!("{base}/{}", p.as_ref()))
            .collect();
        (None, urls)
    } else {
        let ttl_ms = i64::try_from(EMBEDDED_TTL.as_millis()).unwrap_or(i64::MAX);
        let expires = now_ms().saturating_add(ttl_ms);
        if store_paths.is_empty() {
            (Some(expires), Vec::new())
        } else {
            // Never echo backend signing error text in case it contains a URL.
            let presigned = signer
                .signed_urls(Method::GET, &store_paths, EMBEDDED_TTL)
                .await
                .map_err(|_| unavailable("failed to sign direct-read URLs"))?;
            if presigned.len() != store_paths.len() {
                return Err(unavailable("failed to sign direct-read URLs"));
            }
            (
                Some(expires),
                presigned.into_iter().map(Into::into).collect(),
            )
        }
    };
    let files = entries
        .into_iter()
        .zip(urls)
        .map(|((path, entry), url)| LocatedItem {
            path,
            size: entry.size,
            checksum: entry.checksum,
            url,
        })
        .collect();
    Ok((commit.to_string(), expires_at_ms, files, missing))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn unavailable(detail: &str) -> PyErr {
    LedgeError::new_err(format!("direct-reads-unavailable: {detail}"))
}

fn extract_paths(paths: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    if paths.is_instance_of::<PyString>() || paths.is_instance_of::<PyBytes>() {
        return Err(PyTypeError::new_err(
            "paths must be an iterable of path strings, not a single str or bytes",
        ));
    }
    let mut out = Vec::new();
    for item in paths.try_iter()? {
        out.push(item?.extract::<String>()?);
    }
    Ok(out)
}

#[pymethods]
impl Repository {
    /// Resolve `paths` on `reference` to direct-read URLs in one snapshot
    /// (design 0028).
    ///
    /// On a remote repository, batches `POST /api/v1/repos/{repo}/refs/{ref}/locations`
    /// in chunks of 1,000 paths, ensuring every batch resolves to the same commit
    /// (raising `ConcurrentUpdateError` if a branch moves between batches). With
    /// `plain=True`, asks for plain bucket URIs (`s3://…` / `az://…`) when enabled
    /// on the server.
    ///
    /// On an embedded repository, returns `file://` URIs for `local`, presigned
    /// `GET` URLs (or plain bucket URIs when `plain=True`) for `s3`/`azure`, and
    /// raises `LedgeError` (`direct-reads-unavailable`) for `in_memory`.
    ///
    /// Returns a `Locations` record whose `files` (`list[LocatedFile]`) and
    /// `missing` (`list[str]`) preserve input order. Presigned URLs are redacted
    /// in `repr()` and `str()`.
    #[pyo3(signature = (reference, paths, *, plain = false))]
    fn locations<'py>(
        &self,
        py: Python<'py>,
        reference: &str,
        paths: &Bound<'py, PyAny>,
        plain: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let paths = extract_paths(paths)?;
        let (commit, expires_at_ms, files, missing) = match &self.backend {
            RepoBackend::Remote { repo, .. } => {
                let repo = repo.clone();
                let reference = reference.to_owned();
                py.detach(|| runtime().block_on(remote_locations(repo, reference, paths, plain)))
                    .map_err(to_py)?
            }
            RepoBackend::Embedded { repo, direct } => match direct {
                EmbeddedDirect::InMemory => {
                    return Err(unavailable(
                        "in-memory storage does not support direct-read URLs",
                    ));
                }
                EmbeddedDirect::Local { root } => {
                    let (commit, entries, missing) =
                        block(py, repo.resolve_entries(reference, &paths))?;
                    let mut files = Vec::with_capacity(entries.len());
                    for (path, entry) in entries {
                        let obj_path = repo.data_object_path(&entry).map_err(to_py)?;
                        let full = root.join(obj_path.as_ref());
                        let url = url::Url::from_file_path(&full).map_err(|()| {
                            LedgeError::new_err(format!(
                                "could not convert local path to file:// URL: {}",
                                full.display()
                            ))
                        })?;
                        files.push(LocatedItem {
                            path,
                            size: entry.size,
                            checksum: entry.checksum,
                            url: url.into(),
                        });
                    }
                    (commit.to_string(), None, files, missing)
                }
                EmbeddedDirect::Cloud { signer, plain_base } => {
                    let repo = repo.clone();
                    let signer = signer.clone();
                    let plain_base = plain_base.clone();
                    let reference = reference.to_owned();
                    py.detach(|| {
                        runtime().block_on(cloud_locations(
                            repo, signer, plain_base, reference, paths, plain,
                        ))
                    })?
                }
            },
        };
        records::locations(py, &commit, expires_at_ms, files, missing)
    }

    /// Internal: `"embedded"` or the client's direct-read mode (`"auto"`, `"always"`, `"never"`).
    #[pyo3(name = "_direct_mode")]
    fn direct_mode(&self) -> &'static str {
        match &self.backend {
            RepoBackend::Embedded { .. } => "embedded",
            RepoBackend::Remote { direct_mode, .. } => direct_mode.as_str(),
        }
    }

    /// Internal: resolve `path_or_prefix` to `(commit_id, parquet_paths, has_staged)`.
    #[cfg(feature = "tables")]
    #[pyo3(name = "_parquet_targets")]
    fn parquet_targets(
        &self,
        py: Python<'_>,
        reference: &str,
        path_or_prefix: &str,
    ) -> PyResult<(String, Vec<String>, bool)> {
        let repo = self.inner.clone();
        let reference = reference.to_owned();
        let target = path_or_prefix.to_owned();
        let fut = async move {
            let prefix = if target.is_empty() || target.ends_with('/') {
                target.clone()
            } else {
                format!("{target}/")
            };
            let is_exact_target = !target.is_empty() && !target.ends_with('/');
            // Check uncommitted changes first: if none touch target/prefix, we
            // resolve and list strictly against the immutable commit id so
            // multi-page listings can never tear across a moving branch.
            let has_staged = match repo.uncommitted(&reference).await {
                Ok(changes) => changes.iter().any(|c| {
                    (is_exact_target && c.path == target)
                        || (c.path.starts_with(&prefix)
                            && ledge_rs_tables::format_of(&c.path)
                                == Some(ledge_rs_tables::Format::Parquet))
                }),
                Err(core::Error::NotFound(_) | core::Error::Invalid { .. }) => false,
                Err(e) => return Err(e),
            };
            let commit = repo.resolve(&reference).await?.to_string();
            let list_ref = if has_staged {
                reference.as_str()
            } else {
                commit.as_str()
            };
            let paths = if is_exact_target && repo.stat(list_ref, &target).await?.is_some() {
                vec![target.clone()]
            } else {
                let mut found = Vec::new();
                let mut after: Option<String> = None;
                loop {
                    let page = repo
                        .list_page(list_ref, &prefix, after.as_deref(), MAX_PATHS_PER_REQUEST)
                        .await?;
                    for (p, _) in page.items {
                        if ledge_rs_tables::format_of(&p) == Some(ledge_rs_tables::Format::Parquet)
                        {
                            found.push(p);
                        }
                    }
                    let advances = page
                        .next
                        .as_deref()
                        .is_some_and(|n| after.as_deref().is_none_or(|a| n > a));
                    if advances {
                        after = page.next;
                    } else {
                        break;
                    }
                }
                found
            };
            if paths.is_empty() {
                return Err(core::Error::NotFound(format!(
                    "no parquet files found at {reference}:{target}"
                )));
            }
            Ok::<_, core::Error>((commit, paths, has_staged))
        };
        py.detach(|| runtime().block_on(fut)).map_err(to_py)
    }
}
