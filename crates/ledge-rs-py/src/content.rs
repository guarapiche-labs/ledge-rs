//! A file's content as `put`, `commit_files` and `write_table` receive it:
//! bytes, or (with the `tables` feature) a table to encode (#300). Writing
//! it is the same call either way, so those methods have one code path.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{self as core, Repo};
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;

#[cfg(feature = "tables")]
use crate::dataframes::{self, TableArgs, TableError, TableInput};
use crate::errors::to_py;
use crate::runtime;

/// A file's content.
pub(crate) enum Content {
    Bytes(Bytes),
    #[cfg(feature = "tables")]
    Table(Box<TableInput>),
}

/// `data` if it is bytes-like (`bytes`, `bytearray`), without copying `bytes`.
pub(crate) fn bytes_like(data: &Bound<'_, PyAny>) -> Option<Bytes> {
    data.extract::<PyBackedBytes>().ok().map(Bytes::from_owner)
}

/// `data` as bytes, or as a table written with `write_table`'s defaults
/// (#300, decision 2: bytes-like values first).
pub(crate) fn content(py: Python<'_>, path: &str, data: &Bound<'_, PyAny>) -> PyResult<Content> {
    if let Some(b) = bytes_like(data) {
        return Ok(Content::Bytes(b));
    }
    #[cfg(feature = "tables")]
    {
        let t = dataframes::table(py, path, data, &TableArgs::default())?;
        Ok(Content::Table(Box::new(t)))
    }
    #[cfg(not(feature = "tables"))]
    {
        let _ = (py, path);
        Err(pyo3::exceptions::PyTypeError::new_err(format!(
            "expected bytes, got {} (this build has no table support)",
            data.get_type().qualname()?
        )))
    }
}

/// `files` for `commit_files` (`None` deletes the path).
pub(crate) fn contents(
    py: Python<'_>,
    files: BTreeMap<String, Option<Bound<'_, PyAny>>>,
) -> PyResult<BTreeMap<String, Option<Content>>> {
    files
        .into_iter()
        .map(|(path, data)| {
            let c = data.map(|d| content(py, &path, &d)).transpose()?;
            Ok((path, c))
        })
        .collect()
}

/// Why writing content failed.
pub(crate) enum Failed {
    Core(core::Error),
    #[cfg(feature = "tables")]
    Table(TableError),
}

impl From<core::Error> for Failed {
    fn from(e: core::Error) -> Self {
        Self::Core(e)
    }
}

#[cfg(feature = "tables")]
impl From<TableError> for Failed {
    fn from(e: TableError) -> Self {
        Self::Table(e)
    }
}

impl Failed {
    fn into_py(self) -> PyErr {
        match self {
            Self::Core(e) => to_py(e),
            #[cfg(feature = "tables")]
            Self::Table(e) => e.into_py(),
        }
    }
}

/// Write `content` to `path` on `branch` (uncommitted).
pub(crate) async fn put(
    repo: Arc<dyn Repo>,
    branch: &str,
    path: &str,
    content: Content,
    opts: &core::ObjectOptions,
) -> Result<core::Entry, Failed> {
    match content {
        Content::Bytes(b) => Ok(repo.put(branch, path, b, opts).await?),
        #[cfg(feature = "tables")]
        Content::Table(t) => dataframes::encode::put_table(repo, branch, path, *t, opts).await,
    }
}

/// Upload `content` as a data object (for `commit_files`).
pub(crate) async fn upload(repo: Arc<dyn Repo>, content: Content) -> Result<core::Entry, Failed> {
    match content {
        Content::Bytes(b) => Ok(repo.upload(b, &core::ObjectOptions::default()).await?),
        #[cfg(feature = "tables")]
        Content::Table(t) => dataframes::encode::upload_table(repo, *t).await,
    }
}

/// Run `fut` with the GIL released.
pub(crate) fn run<T: Send>(
    py: Python<'_>,
    fut: impl Future<Output = Result<T, Failed>> + Send,
) -> PyResult<T> {
    py.detach(|| runtime().block_on(fut))
        .map_err(Failed::into_py)
}
