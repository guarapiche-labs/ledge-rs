//! Reading a table: [`TableReader`], an Arrow stream fed from storage.

use std::sync::{Arc, Mutex};

use futures::StreamExt;
use futures::stream::BoxStream;
use ledge_rs_core::{self as core, Repo};
use ledge_rs_tables::Format;
use ledge_rs_tables::arrow::array::{RecordBatch, RecordBatchReader};
use ledge_rs_tables::arrow::datatypes::SchemaRef;
use ledge_rs_tables::arrow::error::ArrowError;
use ledge_rs_tables::arrow::ffi::FFI_ArrowSchema;
use ledge_rs_tables::arrow::ffi_stream::FFI_ArrowArrayStream;
use pyo3::prelude::*;
use pyo3::types::PyCapsule;

use crate::errors::LedgeError;
use crate::row_diff::tables_to_py;
use crate::runtime;

/// Record batches read ahead of the consumer by a [`TableReader`].
const READ_AHEAD: usize = 2;

type Batches = BoxStream<'static, Result<RecordBatch, ArrowError>>;

/// One tabular file, read at a commit: pass it to `polars.DataFrame(...)`,
/// `pyarrow.table(...)`, `duckdb.from_arrow(...)` or anything else that takes
/// an Arrow stream (`__arrow_c_stream__`). Its rows stream from storage as the
/// consumer reads them, so it can be consumed once.
#[pyclass(module = "ledgers", frozen)]
pub(crate) struct TableReader {
    schema: SchemaRef,
    path: String,
    commit: String,
    batches: Mutex<Option<Batches>>,
}

/// Open `path` at `reference`, pinned to the commit it resolves to.
pub(crate) fn read_table(
    py: Python<'_>,
    repo: Arc<dyn Repo>,
    reference: &str,
    path: &str,
    columns: Option<Vec<String>>,
) -> PyResult<TableReader> {
    let fut = async move {
        let commit = repo.resolve(reference).await?.to_string();
        let format = Format::for_writing(path);
        let t = ledge_rs_tables::stream::open(repo, &commit, path, format, columns.as_deref())
            .await
            .map_err(|e| match e {
                // Name the ref the caller gave, not the commit it resolved to.
                ledge_rs_tables::Error::Core(core::Error::NotFound(_)) => {
                    ledge_rs_tables::Error::Core(core::Error::NotFound(format!(
                        "{reference}:{path}"
                    )))
                }
                e => e,
            })?;
        Ok::<_, ledge_rs_tables::Error>((commit, t))
    };
    let (commit, t) = py
        .detach(|| runtime().block_on(fut))
        .map_err(tables_to_py)?;
    Ok(TableReader {
        schema: t.schema,
        path: path.into(),
        commit,
        batches: Mutex::new(Some(t.batches)),
    })
}

/// Hands a [`TableReader`]'s batches to an Arrow C stream consumer, read
/// ahead by a task on the runtime.
struct Pump {
    schema: SchemaRef,
    rx: tokio::sync::mpsc::Receiver<Result<RecordBatch, ArrowError>>,
}

impl Iterator for Pump {
    type Item = Result<RecordBatch, ArrowError>;
    fn next(&mut self) -> Option<Self::Item> {
        // A consumer inside the runtime's own async tasks would make
        // `blocking_recv` panic; never let that cross the C interface.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.rx.blocking_recv()))
            .unwrap_or_else(|_| {
                Some(Err(ArrowError::ExternalError(
                    "a ledgers table stream was read from inside an async task".into(),
                )))
            })
    }
}

impl RecordBatchReader for Pump {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
}

#[pymethods]
impl TableReader {
    /// Column names, in order.
    #[getter]
    fn columns(&self) -> Vec<String> {
        self.schema
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect()
    }

    /// The commit the file is read at.
    #[getter]
    fn commit(&self) -> &str {
        &self.commit
    }

    /// Arrow `PyCapsule` interface: the schema.
    fn __arrow_c_schema__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyCapsule>> {
        let schema = FFI_ArrowSchema::try_from(self.schema.as_ref())
            .map_err(|e| LedgeError::new_err(e.to_string()))?;
        PyCapsule::new_with_value(py, schema, c"arrow_schema")
    }

    /// Arrow `PyCapsule` interface: the rows, streamed from storage. A
    /// `TableReader` can be consumed once.
    #[pyo3(signature = (requested_schema = None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyCapsule>> {
        // A requested schema is a hint; returning ours is allowed.
        let _ = requested_schema;
        let mut batches = self
            .batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| {
                LedgeError::new_err(format!(
                    "the TableReader for {} was already consumed; call read_table again",
                    self.path
                ))
            })?;
        let (tx, rx) = tokio::sync::mpsc::channel(READ_AHEAD);
        runtime().spawn(async move {
            while let Some(b) = batches.next().await {
                if tx.send(b).await.is_err() {
                    break; // the consumer let go
                }
            }
        });
        let pump = Pump {
            schema: self.schema.clone(),
            rx,
        };
        let stream = FFI_ArrowArrayStream::new(Box::new(pump));
        PyCapsule::new_with_value(py, stream, c"arrow_array_stream")
    }

    fn __repr__(&self) -> String {
        format!(
            "TableReader(path={:?}, commit={:?}, columns={:?})",
            self.path,
            self.commit,
            self.columns()
        )
    }
}
