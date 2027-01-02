//! Reading a table: [`TableReader`], an Arrow stream fed from storage.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use futures::stream::BoxStream;
use ledge_rs_core::{self as core, Repo};
use ledge_rs_tables::Format;
use ledge_rs_tables::arrow::array::{RecordBatch, RecordBatchIterator, RecordBatchReader};
use ledge_rs_tables::arrow::datatypes::SchemaRef;
use ledge_rs_tables::arrow::error::ArrowError;
use ledge_rs_tables::arrow::ffi::FFI_ArrowSchema;
use ledge_rs_tables::arrow::ffi_stream::FFI_ArrowArrayStream;
use pyo3::prelude::*;
use pyo3::types::PyCapsule;

use crate::errors::{LedgeError, invalid_argument};
use crate::row_diff::tables_to_py;
use crate::runtime;

/// Record batches read ahead of the consumer by a [`TableReader`].
const READ_AHEAD: usize = 2;

const MODE_UNUSED: u8 = 0;
const MODE_STREAM: u8 = 1;
const MODE_BATCHES: u8 = 2;

type Batches = BoxStream<'static, Result<RecordBatch, ArrowError>>;

/// A single Arrow `RecordBatch` wrapped as an Arrow `PyCapsule` stream producer.
#[pyclass(module = "ledgers._ledgers", frozen)]
pub(crate) struct BatchCapsule {
    schema: SchemaRef,
    batch: Mutex<Option<RecordBatch>>,
}

#[pymethods]
impl BatchCapsule {
    fn __arrow_c_schema__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyCapsule>> {
        let schema = FFI_ArrowSchema::try_from(self.schema.as_ref())
            .map_err(|e| LedgeError::new_err(e.to_string()))?;
        PyCapsule::new_with_value(py, schema, c"arrow_schema")
    }

    #[pyo3(signature = (requested_schema = None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyCapsule>> {
        let _ = requested_schema;
        let batch = self
            .batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| LedgeError::new_err("this BatchCapsule was already consumed"))?;
        let reader = RecordBatchIterator::new(std::iter::once(Ok(batch)), self.schema.clone());
        let stream = FFI_ArrowArrayStream::new(Box::new(reader));
        PyCapsule::new_with_value(py, stream, c"arrow_array_stream")
    }
}

/// One tabular file (or concatenated Parquet files), read at a commit: pass it
/// to `polars.DataFrame(...)`, `pyarrow.table(...)`, `duckdb.from_arrow(...)`
/// or anything else that takes an Arrow stream (`__arrow_c_stream__`). Its
/// rows stream from storage as the consumer reads them, so it can be consumed
/// once.
#[pyclass(module = "ledgers", frozen)]
pub(crate) struct TableReader {
    schema: SchemaRef,
    path: String,
    commit: String,
    batches: Arc<tokio::sync::Mutex<Option<Batches>>>,
    mode: AtomicU8,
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
        let t = ledge_rs_tables::stream::open_with_limit(
            repo,
            &commit,
            path,
            format,
            columns.as_deref(),
            None,
        )
        .await
        .map_err(|e| match e {
            // Name the ref the caller gave, not the commit it resolved to.
            ledge_rs_tables::Error::Core(core::Error::NotFound(_)) => {
                ledge_rs_tables::Error::Core(core::Error::NotFound(format!("{reference}:{path}")))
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
        batches: Arc::new(tokio::sync::Mutex::new(Some(t.batches))),
        mode: AtomicU8::new(MODE_UNUSED),
    })
}

struct MultiState {
    repo: Arc<dyn Repo>,
    reference: String,
    expected_schema: SchemaRef,
    remaining_paths: VecDeque<String>,
    columns: Option<Vec<String>>,
    current: Batches,
    remaining_rows: Option<usize>,
}

/// Open one or more Parquet files at `reference` as a single streaming
/// [`TableReader`], lazily opening subsequent files only while `limit` is not
/// yet satisfied.
pub(crate) fn read_parquet_tables(
    py: Python<'_>,
    repo: Arc<dyn Repo>,
    reference: &str,
    paths: Vec<String>,
    columns: Option<Vec<String>>,
    limit: Option<usize>,
) -> PyResult<TableReader> {
    if paths.is_empty() {
        return Err(invalid_argument("paths must not be empty"));
    }
    let first_path = paths[0].clone();
    let label = if paths.len() == 1 {
        first_path.clone()
    } else {
        format!("{} (+{} more)", first_path, paths.len() - 1)
    };
    let reference = reference.to_owned();
    let fut = async move {
        let first = ledge_rs_tables::stream::open_with_limit(
            repo.clone(),
            &reference,
            &first_path,
            Format::Parquet,
            columns.as_deref(),
            limit,
        )
        .await?;
        let schema = first.schema;
        let batches = if limit == Some(0) || paths.len() == 1 {
            first.batches
        } else {
            let state = MultiState {
                repo,
                reference: reference.clone(),
                expected_schema: schema.clone(),
                remaining_paths: paths.into_iter().skip(1).collect(),
                columns,
                current: first.batches,
                remaining_rows: limit,
            };
            futures::stream::try_unfold(state, |mut st| async move {
                loop {
                    if st.remaining_rows == Some(0) {
                        return Ok(None);
                    }
                    if let Some(item) = st.current.next().await {
                        let mut batch = item?;
                        if batch.num_rows() == 0 {
                            continue;
                        }
                        if let Some(rem) = st.remaining_rows.as_mut() {
                            if batch.num_rows() > *rem {
                                batch = batch.slice(0, *rem);
                                *rem = 0;
                            } else {
                                *rem -= batch.num_rows();
                            }
                        }
                        return Ok(Some((batch, st)));
                    }
                    if st.remaining_rows == Some(0) {
                        return Ok(None);
                    }
                    let Some(next_path) = st.remaining_paths.pop_front() else {
                        return Ok(None);
                    };
                    let next = ledge_rs_tables::stream::open_with_limit(
                        st.repo.clone(),
                        &st.reference,
                        &next_path,
                        Format::Parquet,
                        st.columns.as_deref(),
                        st.remaining_rows,
                    )
                    .await
                    .map_err(|e| ArrowError::ExternalError(Box::new(e)))?;
                    if next.schema != st.expected_schema {
                        return Err(ArrowError::SchemaError(format!(
                            "parquet schema mismatch in {next_path}"
                        )));
                    }
                    st.current = next.batches;
                }
            })
            .boxed()
        };
        Ok::<_, ledge_rs_tables::Error>((schema, batches))
    };
    let (schema, batches) = py
        .detach(|| runtime().block_on(fut))
        .map_err(tables_to_py)?;
    Ok(TableReader {
        schema,
        path: label,
        commit: String::new(),
        batches: Arc::new(tokio::sync::Mutex::new(Some(batches))),
        mode: AtomicU8::new(MODE_UNUSED),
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
        if self
            .mode
            .compare_exchange(MODE_UNUSED, MODE_STREAM, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(LedgeError::new_err(format!(
                "the TableReader for {} was already consumed; call read_table again",
                self.path
            )));
        }
        let mut guard = self.batches.try_lock().map_err(|_| {
            LedgeError::new_err(format!(
                "the TableReader for {} is already being read",
                self.path
            ))
        })?;
        let mut batches = guard.take().ok_or_else(|| {
            LedgeError::new_err(format!(
                "the TableReader for {} was already consumed; call read_table again",
                self.path
            ))
        })?;
        drop(guard);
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

    /// Internal: pull the next `RecordBatch` as a `BatchCapsule`, or `None` at EOF.
    #[pyo3(name = "_next_batch")]
    fn next_batch(&self, py: Python<'_>) -> PyResult<Option<BatchCapsule>> {
        match self.mode.compare_exchange(
            MODE_UNUSED,
            MODE_BATCHES,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) | Err(MODE_BATCHES) => {}
            Err(_) => {
                return Err(LedgeError::new_err(format!(
                    "the TableReader for {} was already consumed; call read_table again",
                    self.path
                )));
            }
        }
        let batches = self.batches.clone();
        let next = py
            .detach(|| {
                runtime().block_on(async move {
                    let mut guard = batches.lock().await;
                    let Some(stream) = guard.as_mut() else {
                        return Ok(None);
                    };
                    match stream.next().await {
                        Some(Ok(batch)) => Ok(Some(batch)),
                        Some(Err(e)) => {
                            *guard = None;
                            Err(e)
                        }
                        None => {
                            *guard = None;
                            Ok(None)
                        }
                    }
                })
            })
            .map_err(|e| LedgeError::new_err(e.to_string()))?;
        Ok(next.map(|batch| BatchCapsule {
            schema: self.schema.clone(),
            batch: Mutex::new(Some(batch)),
        }))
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
