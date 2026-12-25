//! Exceptions: `LedgeError` and its subclasses, some also subclassing the
//! matching standard exception (#189), and the mapping from core errors.

use ledge_rs_core as core;
use pyo3::create_exception;
use pyo3::exceptions::{
    PyException, PyFileExistsError, PyFileNotFoundError, PyPermissionError, PyUserWarning,
    PyValueError,
};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyTuple, PyType};

create_exception!(
    ledgers,
    LedgeError,
    PyException,
    "Base class for ledge errors."
);
create_exception!(
    ledgers,
    TypeCoercionWarning,
    PyUserWarning,
    "A table's column was cast because the file format can't store its type (for example a \
     list column written to CSV becomes JSON text). Silence it, or turn it into an error, with \
     `warnings` filters; `write_table(..., strict=True)` refuses the cast instead."
);
create_exception!(
    ledgers,
    ConflictError,
    LedgeError,
    "Merge conflict; `args[1]` lists the paths."
);
create_exception!(
    ledgers,
    HeadMovedError,
    ConflictError,
    "The branch moved since the commit `commit_files` was based on (`expected_head`): \
     nothing was committed. `.paths` lists the files that changed in between (empty with \
     `check=\"exact\"`); `.expected` and `.head` are the two commits. A `ConflictError`."
);
create_exception!(
    ledgers,
    ConcurrentUpdateError,
    LedgeError,
    "The branch moved concurrently; retry."
);
create_exception!(ledgers, NoChangesError, LedgeError, "Nothing to commit.");
create_exception!(
    ledgers,
    NothingToMergeError,
    LedgeError,
    "The destination already contains the source."
);
create_exception!(
    ledgers,
    DirtyBranchError,
    LedgeError,
    "Destination branch has uncommitted changes."
);
create_exception!(
    ledgers,
    BranchProtectedError,
    LedgeError,
    "The branch is protected: it accepts only merges."
);
create_exception!(
    ledgers,
    AuthenticationError,
    LedgeError,
    "The service rejected the credentials."
);

/// Error classes that also subclass the matching standard exception, so
/// callers can write `except FileNotFoundError:` or `except ValueError:`
/// (#189). `create_exception!` takes one base class, so these are created
/// once with `type(name, (LedgeError, <std>), ns)`.
pub(crate) struct StdErrors {
    pub(crate) not_found: Py<PyType>,
    pub(crate) already_exists: Py<PyType>,
    pub(crate) invalid_argument: Py<PyType>,
    pub(crate) permission_denied: Py<PyType>,
    /// A subclass of `NotFoundError`, so existing handlers still catch it.
    pub(crate) commit_collected: Py<PyType>,
}

static STD_ERRORS: PyOnceLock<StdErrors> = PyOnceLock::new();

pub(crate) fn std_errors(py: Python<'_>) -> PyResult<&'static StdErrors> {
    STD_ERRORS.get_or_try_init(py, || {
        let make = |name: &str, doc: &str, std: Bound<'_, PyType>| -> PyResult<Py<PyType>> {
            let bases = PyTuple::new(py, [py.get_type::<LedgeError>(), std])?;
            let ns = PyDict::new(py);
            ns.set_item("__module__", "ledgers")?;
            ns.set_item("__doc__", doc)?;
            Ok(py
                .import("builtins")?
                .getattr("type")?
                .call1((name, bases, ns))?
                .cast_into::<PyType>()?
                .unbind())
        };
        let not_found = make(
            "NotFoundError",
            "Repository, branch, ref or path not found. Also a FileNotFoundError.",
            py.get_type::<PyFileNotFoundError>(),
        )?;
        let commit_collected = {
            let bases = PyTuple::new(py, [not_found.bind(py).clone()])?;
            let ns = PyDict::new(py);
            ns.set_item("__module__", "ledgers")?;
            ns.set_item(
                "__doc__",
                "The commit was garbage-collected: some of its data was deleted, so it can't \
                 be read in full or used for a branch, tag, reset or merge. A NotFoundError.",
            )?;
            py.import("builtins")?
                .getattr("type")?
                .call1(("CommitCollectedError", bases, ns))?
                .cast_into::<PyType>()?
                .unbind()
        };
        Ok(StdErrors {
            not_found,
            commit_collected,
            already_exists: make(
                "AlreadyExistsError",
                "Repository, branch or tag already exists. Also a FileExistsError.",
                py.get_type::<PyFileExistsError>(),
            )?,
            invalid_argument: make(
                "InvalidArgumentError",
                "Malformed name, path or ref. Also a ValueError.",
                py.get_type::<PyValueError>(),
            )?,
            permission_denied: make(
                "PermissionDeniedError",
                "The caller may not do this (admin only). Also a PermissionError.",
                py.get_type::<PyPermissionError>(),
            )?,
        })
    })
}

/// An exception of one of the [`StdErrors`] classes.
fn std_error(pick: fn(&StdErrors) -> &Py<PyType>, msg: String) -> PyErr {
    Python::attach(|py| match std_errors(py) {
        Ok(t) => PyErr::from_type(pick(t).bind(py).clone(), msg),
        Err(e) => e,
    })
}

pub(crate) fn invalid_argument(msg: impl Into<String>) -> PyErr {
    std_error(|t| &t.invalid_argument, msg.into())
}

#[allow(clippy::needless_pass_by_value)] // used as `map_err(to_py)`
pub(crate) fn to_py(e: core::Error) -> PyErr {
    let msg = e.to_string();
    match e {
        core::Error::NotFound(_) => std_error(|t| &t.not_found, msg),
        core::Error::AlreadyExists(_) => std_error(|t| &t.already_exists, msg),
        core::Error::Invalid { .. } => invalid_argument(msg),
        core::Error::Conflict(paths) => ConflictError::new_err((msg, paths)),
        core::Error::HeadMoved {
            expected,
            head,
            paths,
            ..
        } => head_moved(msg, &paths, expected, head),
        core::Error::ConcurrentUpdate(_) => ConcurrentUpdateError::new_err(msg),
        core::Error::NoChanges(_) => NoChangesError::new_err(msg),
        core::Error::NothingToMerge(_) => NothingToMergeError::new_err(msg),
        core::Error::DestinationDirty(_) => DirtyBranchError::new_err(msg),
        core::Error::BranchProtected(_) => BranchProtectedError::new_err(msg),
        core::Error::Unauthenticated(_) => AuthenticationError::new_err(msg),
        core::Error::Forbidden(_) => std_error(|t| &t.permission_denied, msg),
        core::Error::CommitCollected(_) => std_error(|t| &t.commit_collected, msg),
        _ => LedgeError::new_err(msg),
    }
}

/// A `HeadMovedError` with its attributes (design 0017). Like
/// `ConflictError`, `args[1]` lists the paths.
fn head_moved(
    msg: String,
    paths: &[String],
    expected: core::CommitId,
    head: core::CommitId,
) -> PyErr {
    Python::attach(|py| {
        let err = HeadMovedError::new_err((msg, paths.to_vec()));
        let value = err.value(py);
        let set = || -> PyResult<()> {
            value.setattr("paths", paths.to_vec())?;
            value.setattr("expected", expected.to_string())?;
            value.setattr("head", head.to_string())?;
            Ok(())
        };
        match set() {
            Ok(()) => err,
            Err(e) => e,
        }
    })
}
