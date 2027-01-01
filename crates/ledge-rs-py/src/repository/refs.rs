//! Branches, tags, ref resolution and branch protection.

use std::collections::BTreeMap;

use pyo3::prelude::*;

use super::Repository;
use crate::{block, records};

#[pymethods]
impl Repository {
    /// Protected-branch patterns (they accept only merges).
    fn protected_branches(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        block(py, self.inner.protected_branches())
    }

    /// Replace the protected-branch patterns (`*` and `?` globs).
    fn set_protected_branches(&self, py: Python<'_>, patterns: Vec<String>) -> PyResult<()> {
        block(py, self.inner.set_protected_branches(patterns))
    }

    /// Days a deleted branch or tag, or a head left by a hard reset, stays
    /// recoverable. 0: not at all.
    fn recovery_window(&self, py: Python<'_>) -> PyResult<u32> {
        block(py, self.inner.recovery_window())
    }

    /// Change how many days branches deleted from now on stay recoverable
    /// (0: not at all, at most 3650).
    fn set_recovery_window(&self, py: Python<'_>, days: u32) -> PyResult<()> {
        block(py, self.inner.set_recovery_window(days))
    }

    /// What can still be recovered, newest first: deleted branches and tags,
    /// and heads left by a hard reset, each a `DeletedBranch`. Bring one back
    /// with `create_branch(name, commit)`.
    fn deleted_branches<'py>(&self, py: Python<'py>) -> PyResult<Vec<Bound<'py, PyAny>>> {
        block(py, self.inner.deleted_branches())?
            .into_iter()
            .map(|t| records::deleted_branch(py, t))
            .collect()
    }

    /// Stop keeping a deleted branch (its `id` in `deleted_branches`) before
    /// its window ends, so the next `gc` may delete its data.
    fn purge_deleted(&self, py: Python<'_>, id: &str) -> PyResult<()> {
        block(py, self.inner.purge_deleted(id))
    }

    /// Branch names, sorted.
    fn branches(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        block(py, self.inner.branches())
    }

    /// Create `name` at the commit `source` points to. Returns that commit id.
    #[pyo3(signature = (name, source = None))]
    fn create_branch(&self, py: Python<'_>, name: &str, source: Option<&str>) -> PyResult<String> {
        let source = source.map_or_else(|| self.inner.default_branch().to_owned(), str::to_owned);
        Ok(block(py, self.inner.create_branch(name, &source))?.to_string())
    }

    /// Delete a branch and its uncommitted changes.
    fn delete_branch(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        block(py, self.inner.delete_branch(name))
    }

    /// Tag the commit `reference` points to.
    fn create_tag(&self, py: Python<'_>, name: &str, reference: &str) -> PyResult<String> {
        Ok(block(py, self.inner.create_tag(name, reference))?.to_string())
    }

    /// Tags as `{name: commit_id}`.
    fn tags(&self, py: Python<'_>) -> PyResult<BTreeMap<String, String>> {
        Ok(block(py, self.inner.tags())?
            .into_iter()
            .map(|(n, c)| (n, c.to_string()))
            .collect())
    }

    /// Delete a tag.
    fn delete_tag(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        block(py, self.inner.delete_tag(name))
    }

    /// Commit id a ref expression resolves to (`main`, `v1`, `main~2`, `abc123`…).
    fn resolve(&self, py: Python<'_>, reference: &str) -> PyResult<String> {
        Ok(block(py, self.inner.resolve(reference))?.to_string())
    }
}
