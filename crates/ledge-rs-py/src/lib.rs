//! Python bindings for ledge-rs, built with `PyO3` and maturin.
//!
//! The compiled module is `ledgers._ledgers`; the public Python API is
//! re-exported from `python/ledgers/__init__.py`. The API is synchronous:
//! each call runs the async core on a shared Tokio runtime with the GIL
//! released.
//!
//! `Repository` wraps `Arc<dyn Repo>`: the same methods work on an embedded
//! repository (`in_memory`, `local`, `s3`, `azure`) and on one served by
//! `ledge-server` (`connect`).

use std::future::Future;
use std::sync::OnceLock;

use ledge_rs_core as core;
use pyo3::prelude::*;

#[cfg(feature = "tables")]
mod arrow_ffi;
mod catalog;
mod content;
#[cfg(feature = "tables")]
mod dataframes;
mod errors;
mod records;
mod repository;
#[cfg(feature = "tables")]
mod row_diff;
#[cfg(feature = "tables")]
mod rows;
mod stores;
mod stream_upload;

use catalog::Catalog;
use errors::{
    AuthenticationError, BranchProtectedError, ConcurrentUpdateError, ConflictError,
    DirtyBranchError, LedgeError, NoChangesError, NothingToMergeError, std_errors, to_py,
};
use records::{
    Change, CommitInfo, FsckProblem, FsckReport, GcReport, ObjectStat, SignatureProblem,
    SignatureReport,
};
use repository::Repository;
use repository::run_branch::RunBranch;
#[cfg(feature = "tables")]
use row_diff::{RowDiff, Rows};
use stream_upload::ObjectWriter;

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("ledgers")
            .build()
            .expect("tokio runtime")
    })
}

/// Run a core future to completion with the GIL released.
fn block<T: Send, F: Future<Output = core::Result<T>> + Send>(
    py: Python<'_>,
    fut: F,
) -> PyResult<T> {
    py.detach(|| runtime().block_on(fut)).map_err(to_py)
}

/// Native extension module.
#[pymodule]
#[pyo3(name = "_ledgers")]
fn native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("__version__", core::VERSION)?;
    m.add_class::<Repository>()?;
    m.add_class::<Catalog>()?;
    m.add_class::<ObjectStat>()?;
    m.add_class::<Change>()?;
    m.add_class::<CommitInfo>()?;
    m.add_class::<GcReport>()?;
    m.add_class::<FsckProblem>()?;
    m.add_class::<FsckReport>()?;
    m.add_class::<SignatureProblem>()?;
    m.add_class::<SignatureReport>()?;
    m.add_class::<ObjectWriter>()?;
    m.add_class::<RunBranch>()?;
    #[cfg(feature = "tables")]
    {
        m.add_class::<RowDiff>()?;
        m.add_class::<Rows>()?;
        m.add_class::<dataframes::TableReader>()?;
        m.add(
            "TypeCoercionWarning",
            py.get_type::<errors::TypeCoercionWarning>(),
        )?;
    }
    for (name, ty) in [
        ("LedgeError", py.get_type::<LedgeError>()),
        ("ConflictError", py.get_type::<ConflictError>()),
        (
            "ConcurrentUpdateError",
            py.get_type::<ConcurrentUpdateError>(),
        ),
        ("NoChangesError", py.get_type::<NoChangesError>()),
        ("NothingToMergeError", py.get_type::<NothingToMergeError>()),
        ("DirtyBranchError", py.get_type::<DirtyBranchError>()),
        (
            "BranchProtectedError",
            py.get_type::<BranchProtectedError>(),
        ),
        ("AuthenticationError", py.get_type::<AuthenticationError>()),
    ] {
        m.add(name, ty)?;
    }
    let std = std_errors(py)?;
    for (name, ty) in [
        ("NotFoundError", &std.not_found),
        ("AlreadyExistsError", &std.already_exists),
        ("InvalidArgumentError", &std.invalid_argument),
        ("PermissionDeniedError", &std.permission_denied),
        ("CommitCollectedError", &std.commit_collected),
    ] {
        m.add(name, ty.clone_ref(py))?;
    }
    Ok(())
}
