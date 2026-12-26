//! Committing, merging, undoing, comparing and history.

use std::collections::BTreeMap;

use futures::{StreamExt, TryStreamExt};
use ledge_rs_core as core;
use pyo3::prelude::*;
use pyo3::types::PyDict;

use super::{Repository, UPLOAD_CONCURRENCY, change_kind, strategy};
use crate::block;
use crate::content::{self, Failed};
use crate::errors::{CommitCombinedWarning, invalid_argument};

#[pymethods]
impl Repository {
    /// Commit uncommitted changes on `branch`. Returns the commit id.
    ///
    /// If another commit published changes staged on the branch before this
    /// one, possibly including yours, it warns with `CommitCombinedWarning`
    /// and returns the commit whose history holds them (design 0018).
    #[pyo3(signature = (branch, message, metadata = None, *, author = None))]
    fn commit(
        &self,
        py: Python<'_>,
        branch: &str,
        message: &str,
        metadata: Option<BTreeMap<String, String>>,
        author: Option<String>,
    ) -> PyResult<String> {
        let c = block(
            py,
            self.inner
                .commit(branch, message, metadata.unwrap_or_default(), author),
        )?;
        if c.combined {
            let msg = format!(
                "commit on {branch}: another commit published changes staged before this one, \
                 possibly including yours; they are in the history of {}",
                c.id
            );
            PyErr::warn(
                py,
                &py.get_type::<CommitCombinedWarning>(),
                &std::ffi::CString::new(msg).map_err(|e| invalid_argument(e.to_string()))?,
                1,
            )?;
        }
        Ok(c.id.to_string())
    }

    /// Upload `files` and commit them to `branch` in one atomic step,
    /// bypassing staging. A value is `bytes`, a table (written like
    /// `write_table` with its defaults, by the path's extension), or `None`
    /// to delete the path. Returns the commit id.
    #[pyo3(signature = (branch, files, message, metadata = None, *, author = None))]
    fn commit_files(
        &self,
        py: Python<'_>,
        branch: &str,
        files: BTreeMap<String, Option<Bound<'_, PyAny>>>,
        message: &str,
        metadata: Option<BTreeMap<String, String>>,
        author: Option<String>,
    ) -> PyResult<String> {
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
                .commit_changes(branch, changes, message, metadata, author)
                .await?)
        };
        Ok(content::run(py, fut)?.to_string())
    }

    /// Uncommitted changes on `branch`: list of `(path, kind)`.
    fn uncommitted(&self, py: Python<'_>, branch: &str) -> PyResult<Vec<(String, &'static str)>> {
        Ok(block(py, self.inner.uncommitted(branch))?
            .into_iter()
            .map(|c| {
                let k = change_kind(&c);
                (c.path, k)
            })
            .collect())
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

    /// Committed differences between two refs: list of `(path, 'added'|'removed'|'changed')`.
    fn diff(
        &self,
        py: Python<'_>,
        left: &str,
        right: &str,
    ) -> PyResult<Vec<(String, &'static str)>> {
        Ok(block(py, self.inner.diff(left, right))?
            .into_iter()
            .map(|c| {
                let k = change_kind(&c);
                (c.path, k)
            })
            .collect())
    }

    /// First-parent history: list of dicts with `id`, `message`, `parents`, `committer`, `author`, `time_ms`, `metadata`.
    /// With `path`, only the commits that changed it (a file, and the directory
    /// `path/`; with a trailing `/`, only the directory).
    #[pyo3(signature = (reference, limit = 100, *, path = None))]
    fn log<'py>(
        &self,
        py: Python<'py>,
        reference: &str,
        limit: usize,
        path: Option<&str>,
    ) -> PyResult<Vec<Bound<'py, PyDict>>> {
        let commits = match path {
            Some(path) => block(py, self.inner.history(reference, path, limit))?,
            None => block(py, self.inner.log(reference, limit))?,
        };
        commits
            .into_iter()
            .map(|(id, c)| {
                let d = PyDict::new(py);
                d.set_item("id", id.to_string())?;
                d.set_item("message", c.message)?;
                d.set_item(
                    "parents",
                    c.parents
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>(),
                )?;
                d.set_item("committer", c.committer)?;
                d.set_item("author", c.author)?;
                d.set_item("time_ms", c.time_ms)?;
                d.set_item("metadata", c.metadata)?;
                Ok(d)
            })
            .collect()
    }
}
