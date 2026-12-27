//! `with repo.run_branch(...) as branch:` context manager (#195 / PY-07).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ledge_rs_core::{self as core, Repo};
use pyo3::prelude::*;

use super::{Repository, strategy};
use crate::block;
use crate::errors::{LedgeError, invalid_argument, to_py};
use crate::runtime;

struct RunState {
    entered: bool,
    base_commit: Option<core::CommitId>,
    commit_id: Option<String>,
    merge_commit_id: Option<String>,
}

/// Context manager returned by `Repository.run_branch`.
///
/// Entering creates the branch and yields its name (`str`). On clean exit,
/// uncommitted changes are committed, then merged into `merge_into` (if set),
/// and the branch is deleted (if `delete_on_merge=True`). If the block raises
/// (including `KeyboardInterrupt`), the branch is deleted when
/// `delete_on_error=True` **only if no commits were made on it**; if commits
/// already exist on the branch, it is preserved so committed work is never
/// lost. Likewise, if `merge` itself fails (for example `ConflictError`), the
/// committed branch is kept.
#[pyclass(frozen, module = "ledgers")]
pub(crate) struct RunBranch {
    repo: Arc<dyn Repo>,
    name: String,
    source: String,
    merge_into: Option<String>,
    message: Option<String>,
    metadata: BTreeMap<String, String>,
    strategy: core::MergeStrategy,
    author: Option<String>,
    delete_on_merge: bool,
    delete_on_error: bool,
    state: Mutex<RunState>,
}

#[pymethods]
impl RunBranch {
    /// Name of the run branch.
    #[getter]
    fn name(&self) -> &str {
        &self.name
    }

    /// Ref the run branch is created from.
    #[getter]
    fn source(&self) -> &str {
        &self.source
    }

    /// Destination branch to merge into on clean exit, or `None`.
    #[getter]
    fn merge_into(&self) -> Option<&str> {
        self.merge_into.as_deref()
    }

    /// Commit id created on exit for uncommitted changes, or `None`.
    #[getter]
    fn commit_id(&self) -> PyResult<Option<String>> {
        let g = self
            .state
            .lock()
            .map_err(|e| LedgeError::new_err(e.to_string()))?;
        Ok(g.commit_id.clone())
    }

    /// Merge commit id created on `merge_into`, or `None`.
    #[getter]
    fn merge_commit_id(&self) -> PyResult<Option<String>> {
        let g = self
            .state
            .lock()
            .map_err(|e| LedgeError::new_err(e.to_string()))?;
        Ok(g.merge_commit_id.clone())
    }

    fn __enter__(&self, py: Python<'_>) -> PyResult<String> {
        {
            let g = self
                .state
                .lock()
                .map_err(|e| LedgeError::new_err(e.to_string()))?;
            if g.entered {
                return Err(invalid_argument(
                    "RunBranch cannot be entered more than once",
                ));
            }
        }
        let base_commit = block(py, self.repo.create_branch(&self.name, &self.source))?;
        let mut g = self
            .state
            .lock()
            .map_err(|e| LedgeError::new_err(e.to_string()))?;
        g.entered = true;
        g.base_commit = Some(base_commit);
        Ok(self.name.clone())
    }

    fn __exit__(
        &self,
        py: Python<'_>,
        exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        if exc_type.is_some() {
            if self.delete_on_error {
                let base_commit = self.state.lock().ok().and_then(|g| g.base_commit);
                if let Some(base) = base_commit {
                    // Never delete committed work on error or Ctrl-C: only
                    // remove the branch when its head is still at `base`.
                    let head = py.detach(|| runtime().block_on(self.repo.resolve(&self.name)));
                    if head.is_ok_and(|cur| cur == base) {
                        let _ =
                            py.detach(|| runtime().block_on(self.repo.delete_branch(&self.name)));
                    }
                }
            }
            return Ok(false);
        }

        let msg = self
            .message
            .clone()
            .unwrap_or_else(|| format!("Run {}", self.name));

        // 1. Commit any uncommitted changes left on the branch.
        let commit_res = py.detach(|| {
            runtime().block_on(self.repo.commit(
                &self.name,
                &msg,
                self.metadata.clone(),
                self.author.clone(),
            ))
        });
        let commit_id = match commit_res {
            Ok(id) => Some(id.to_string()),
            Err(core::Error::NoChanges(_)) => None,
            Err(e) => return Err(to_py(e)),
        };
        if let Some(id) = commit_id {
            let mut g = self
                .state
                .lock()
                .map_err(|e| LedgeError::new_err(e.to_string()))?;
            g.commit_id = Some(id);
        }

        // 2. Merge into `merge_into` (if configured) and delete the branch on success.
        if let Some(dest) = &self.merge_into {
            let opts = core::MergeOptions {
                strategy: self.strategy,
                message: msg,
                metadata: self.metadata.clone(),
            };
            let merge_res = py.detach(|| {
                runtime().block_on(
                    self.repo
                        .merge(&self.name, dest, &opts, self.author.clone()),
                )
            });
            match merge_res {
                Ok(id) => {
                    let mut g = self
                        .state
                        .lock()
                        .map_err(|e| LedgeError::new_err(e.to_string()))?;
                    g.merge_commit_id = Some(id.to_string());
                }
                Err(core::Error::NothingToMerge(_)) => {}
                Err(e) => return Err(to_py(e)),
            }
            if self.delete_on_merge {
                block(py, self.repo.delete_branch(&self.name))?;
            }
        }
        Ok(false)
    }

    fn __repr__(&self) -> String {
        format!(
            "RunBranch(name={:?}, source={:?}, merge_into={:?})",
            self.name, self.source, self.merge_into
        )
    }
}

#[pymethods]
impl Repository {
    /// Context manager for an ephemeral run branch: creates `name` from
    /// `source` (default: `merge_into` if set, otherwise `default_branch`),
    /// yields `name`, commits uncommitted changes and merges into `merge_into`
    /// on success, and cleans up on an exception (`delete_on_error`).
    ///
    /// On an exception (including `KeyboardInterrupt`), the branch is deleted
    /// only when no commits were made on it; if commits already exist on the
    /// branch, it is kept so committed work is never lost. After a successful
    /// merge, the run branch is deleted unless `delete_on_merge=False`. If
    /// `merge` fails (e.g. `ConflictError`), the committed branch is preserved.
    #[pyo3(signature = (
        name,
        *,
        source = None,
        merge_into = None,
        message = None,
        metadata = None,
        strategy = "fail",
        author = None,
        delete_on_merge = true,
        delete_on_error = true,
    ))]
    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    fn run_branch(
        &self,
        name: String,
        source: Option<String>,
        merge_into: Option<String>,
        message: Option<String>,
        metadata: Option<BTreeMap<String, String>>,
        strategy: &str,
        author: Option<String>,
        delete_on_merge: bool,
        delete_on_error: bool,
    ) -> PyResult<RunBranch> {
        let strategy = self::strategy(strategy)?;
        let source = source
            .or_else(|| merge_into.clone())
            .unwrap_or_else(|| self.inner.default_branch().to_owned());
        Ok(RunBranch {
            repo: Arc::clone(&self.inner),
            name,
            source,
            merge_into,
            message,
            metadata: metadata.unwrap_or_default(),
            strategy,
            author,
            delete_on_merge,
            delete_on_error,
            state: Mutex::new(RunState {
                entered: false,
                base_commit: None,
                commit_id: None,
                merge_commit_id: None,
            }),
        })
    }
}
