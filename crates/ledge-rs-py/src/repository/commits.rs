//! Committing, merging, undoing, comparing and history.

use std::collections::BTreeMap;

use futures::{StreamExt, TryStreamExt};
use ledge_rs_core as core;
use pyo3::prelude::*;
use pyo3::types::PyList;

use super::{Repository, UPLOAD_CONCURRENCY, change_kind, strategy};
use crate::block;
use crate::content::{self, Failed};
use crate::errors::invalid_argument;
use crate::records;

#[pymethods]
impl Repository {
    /// Commit uncommitted changes on `branch`. Returns the commit id.
    #[pyo3(signature = (branch, message, metadata = None, *, author = None))]
    fn commit(
        &self,
        py: Python<'_>,
        branch: &str,
        message: &str,
        metadata: Option<BTreeMap<String, String>>,
        author: Option<String>,
    ) -> PyResult<String> {
        Ok(block(
            py,
            self.inner
                .commit(branch, message, metadata.unwrap_or_default(), author),
        )?
        .to_string())
    }

    /// Upload `files` and commit them to `branch` in one atomic step,
    /// bypassing staging. A value is `bytes`, a table (written like
    /// `write_table` with its defaults, by the path's extension), or `None`
    /// to delete the path. Returns the commit id.
    ///
    /// `expected_head` is the commit the files are based on: take
    /// `repo.resolve(branch)` before preparing them. If one of these paths
    /// changed on the branch since then, nothing is committed and
    /// `HeadMovedError` names them. `check="exact"` fails if the branch moved
    /// at all. `expected_head="any"` commits without a check.
    #[pyo3(signature = (branch, files, message, metadata = None, *, expected_head, author = None, check = None))]
    #[allow(clippy::too_many_arguments)] // the Python signature
    fn commit_files(
        &self,
        py: Python<'_>,
        branch: &str,
        files: BTreeMap<String, Option<Bound<'_, PyAny>>>,
        message: &str,
        metadata: Option<BTreeMap<String, String>>,
        expected_head: &str,
        author: Option<String>,
        check: Option<&str>,
    ) -> PyResult<String> {
        let expected = parse_expected(expected_head, check)?;
        let files = content::contents(py, files)?;
        let repo = self.inner.clone();
        let fut = async move {
            // Upload concurrently (#189): with ~25 ms per request, 200 files
            // take ~0.3 s instead of ~5 s. Bounded, so memory and connections
            // stay flat for big batches. Tables stream (#300).
            let changes: BTreeMap<String, Option<core::Entry>> = futures::stream::iter(files)
                .map(|(path, content)| {
                    let repo = repo.clone();
                    async move {
                        let entry = match content {
                            Some(c) => Some(content::upload(repo, c).await?),
                            None => None,
                        };
                        Ok::<_, Failed>((path, entry))
                    }
                })
                .buffer_unordered(UPLOAD_CONCURRENCY)
                .try_collect()
                .await?;
            let metadata = metadata.unwrap_or_default();
            Ok(repo
                .commit_changes(branch, changes, expected, message, metadata, author)
                .await?)
        };
        Ok(content::run(py, fut)?.to_string())
    }

    /// Uncommitted changes on `branch`: list of `(path, kind)`, or with
    /// `detail=True`, list of `Change` records carrying `before` and `after`
    /// `ObjectStat` entries.
    #[pyo3(signature = (branch, *, detail = false))]
    fn uncommitted<'py>(
        &self,
        py: Python<'py>,
        branch: &str,
        detail: bool,
    ) -> PyResult<Bound<'py, PyList>> {
        let changes = block(py, self.inner.uncommitted(branch))?;
        let out = PyList::empty(py);
        for c in changes {
            if detail {
                out.append(records::change(py, c)?)?;
            } else {
                let k = change_kind(&c);
                out.append((c.path, k))?;
            }
        }
        Ok(out)
    }

    /// Discard uncommitted changes on `branch`: all, those under `prefix`, or one `path`.
    #[pyo3(signature = (branch, *, prefix = None, path = None))]
    fn reset(
        &self,
        py: Python<'_>,
        branch: &str,
        prefix: Option<String>,
        path: Option<String>,
    ) -> PyResult<()> {
        let scope = match (prefix, path) {
            (None, None) => core::ResetScope::All,
            (Some(p), None) => core::ResetScope::Prefix(p),
            (None, Some(p)) => core::ResetScope::Path(p),
            (Some(_), Some(_)) => {
                return Err(invalid_argument("pass prefix or path, not both"));
            }
        };
        block(py, self.inner.reset(branch, scope))
    }

    /// Point `branch` at `to` and discard its uncommitted changes (git `reset --hard`).
    fn reset_hard(&self, py: Python<'_>, branch: &str, to: &str) -> PyResult<String> {
        Ok(block(py, self.inner.reset_hard(branch, to))?.to_string())
    }

    /// New commit on `branch` undoing `reference` (git `revert`; `parent` is git's `-m`).
    #[pyo3(signature = (branch, reference, parent = None, *, author = None))]
    fn revert(
        &self,
        py: Python<'_>,
        branch: &str,
        reference: &str,
        parent: Option<usize>,
        author: Option<String>,
    ) -> PyResult<String> {
        Ok(block(py, self.inner.revert(branch, reference, parent, author))?.to_string())
    }

    /// Merge `source` into branch `dest`. `strategy`: 'fail', 'source-wins' or 'dest-wins'.
    #[pyo3(signature = (source, dest, strategy = "fail", message = "", *, author = None))]
    fn merge(
        &self,
        py: Python<'_>,
        source: &str,
        dest: &str,
        strategy: &str,
        message: &str,
        author: Option<String>,
    ) -> PyResult<String> {
        let opts = core::MergeOptions {
            strategy: self::strategy(strategy)?,
            message: message.to_owned(),
            metadata: BTreeMap::new(),
        };
        Ok(block(py, self.inner.merge(source, dest, &opts, author))?.to_string())
    }

    /// Committed differences between two refs: list of
    /// `(path, 'added'|'removed'|'changed')`, or with `detail=True`, list of
    /// `Change` records carrying `before` and `after` `ObjectStat` entries.
    #[pyo3(signature = (left, right, *, detail = false))]
    fn diff<'py>(
        &self,
        py: Python<'py>,
        left: &str,
        right: &str,
        detail: bool,
    ) -> PyResult<Bound<'py, PyList>> {
        let changes = block(py, self.inner.diff(left, right))?;
        let out = PyList::empty(py);
        for c in changes {
            if detail {
                out.append(records::change(py, c)?)?;
            } else {
                let k = change_kind(&c);
                out.append((c.path, k))?;
            }
        }
        Ok(out)
    }

    /// First-parent history: list of `CommitInfo` records (`id`, `message`,
    /// `parents`, `committer`, `author`, `committed_at`, `time_ms`, `metadata`).
    /// With `path`, only the commits that changed it (a file, and the directory
    /// `path/`; with a trailing `/`, only the directory).
    #[pyo3(signature = (reference, limit = 100, *, path = None))]
    fn log<'py>(
        &self,
        py: Python<'py>,
        reference: &str,
        limit: usize,
        path: Option<&str>,
    ) -> PyResult<Vec<Bound<'py, PyAny>>> {
        let commits = match path {
            Some(path) => block(py, self.inner.history(reference, path, limit))?,
            None => block(py, self.inner.log(reference, limit))?,
        };
        commits
            .into_iter()
            .map(|(id, c)| records::commit_info(py, id, c))
            .collect()
    }
}

/// `commit_files`' `expected_head` and `check` (design 0017).
fn parse_expected(expected_head: &str, check: Option<&str>) -> PyResult<core::ExpectedHead> {
    if expected_head == "any" {
        return match check {
            None => Ok(core::ExpectedHead::Any),
            Some(_) => Err(invalid_argument(
                "check needs a commit id in expected_head, not 'any'",
            )),
        };
    }
    let id: core::CommitId = expected_head.parse().map_err(|_| {
        invalid_argument(format!(
            "expected_head must be a commit id (repo.resolve(branch)) or 'any', not {expected_head:?}"
        ))
    })?;
    match check {
        None | Some("paths") => Ok(core::ExpectedHead::Paths(id)),
        Some("exact") => Ok(core::ExpectedHead::Exact(id)),
        Some(other) => Err(invalid_argument(format!(
            "check must be 'paths' or 'exact', not {other:?}"
        ))),
    }
}
