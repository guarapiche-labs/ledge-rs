//! DataFrames in and out (#300): `write_table` and `read_table`, and tables
//! as values in `put` and `commit_files`.
//!
//! - **In:** anything that exports the Arrow `PyCapsule` interface
//!   (`__arrow_c_stream__`): Polars, pandas 2.2+, PyArrow, DuckDB, ... pandas
//!   without it goes through `pyarrow.Table.from_pandas`.
//! - **Encoding** (`ledge_rs_tables::write`) runs on a blocking thread with
//!   the GIL released, pulling one record batch at a time from the producer
//!   and streaming the encoded file into the upload, so memory stays bounded.
//! - **Out:** `read_table` returns a [`TableReader`], which exports
//!   `__arrow_c_stream__` and streams the file's batches from storage.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::Write;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use ledge_rs_core::{self as core, Repo};
use ledge_rs_tables::Format;
use ledge_rs_tables::arrow::array::{RecordBatch, RecordBatchReader};
use ledge_rs_tables::arrow::datatypes::SchemaRef;
use ledge_rs_tables::arrow::error::ArrowError;
use ledge_rs_tables::arrow::ffi::FFI_ArrowSchema;
use ledge_rs_tables::arrow::ffi_stream::{FFI_ArrowArrayStream, RecordBatchStreamReader};
use ledge_rs_tables::write::{Compression, Plan, TableWriter, WriteOptions};
use pyo3::exceptions::{PyImportError, PyTypeError};
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::{PyCapsule, PyDict};

use crate::arrow_ffi::import_stream;
use crate::errors::{LedgeError, TypeCoercionWarning, invalid_argument, to_py};
use crate::row_diff::tables_to_py;
use crate::runtime;

/// The Parquet footer's `created_by`: fixed, with no version, so upgrading
/// ledge never turns unchanged data into a change (#300, decision 4).
const CREATED_BY: &str = "ledge-rs-py";

/// Encoded bytes are sent to the upload in pieces of about this size.
const PIECE: usize = 1024 * 1024;

/// Encoded pieces waiting for the upload (so at most `QUEUE * PIECE` bytes).
const QUEUE: usize = 4;

/// Record batches read ahead of the consumer by a [`TableReader`].
const READ_AHEAD: usize = 2;

/// How to turn a table into a file (`write_table`'s keyword arguments;
/// `put` and `commit_files` use the defaults).
#[derive(Debug, Default)]
pub(crate) struct TableArgs {
    pub(crate) compression: Option<String>,
    pub(crate) compression_level: Option<i32>,
    pub(crate) row_group_size: Option<usize>,
    pub(crate) index: bool,
    pub(crate) strict: bool,
}

/// A file's content, as given to `put`, `commit_files` or `write_table`.
pub(crate) enum Content {
    Bytes(Bytes),
    Table(Box<TableInput>),
}

/// A table to encode: the producer's stream, and how to write it.
pub(crate) struct TableInput {
    reader: RecordBatchStreamReader,
    plan: Plan,
    opts: WriteOptions,
}

/// `data` as bytes, or as a table to encode for `path` (#300, decision 2:
/// bytes-like values first, then Arrow-exportable tables, then pandas).
pub(crate) fn content(
    py: Python<'_>,
    path: &str,
    data: &Bound<'_, PyAny>,
    args: &TableArgs,
) -> PyResult<Content> {
    if let Ok(b) = data.extract::<PyBackedBytes>() {
        return Ok(Content::Bytes(Bytes::from_owner(b)));
    }
    let format = Format::for_writing(path);
    let opts = write_options(format, args)?;
    let reader = table_reader(py, data, args.index)?;
    let plan = plan(py, format, path, &reader.schema(), args.strict)?;
    Ok(Content::Table(Box::new(TableInput { reader, plan, opts })))
}

fn write_options(format: Format, args: &TableArgs) -> PyResult<WriteOptions> {
    if format != Format::Parquet && (args.compression.is_some() || args.row_group_size.is_some()) {
        return Err(invalid_argument(format!(
            "compression and row_group_size apply to Parquet only, not {}",
            format.name()
        )));
    }
    if args.compression_level.is_some() && args.compression.is_none() {
        return Err(invalid_argument(
            "compression_level needs compression (e.g. compression=\"zstd\")",
        ));
    }
    let compression = match &args.compression {
        Some(c) => Compression::parse(c, args.compression_level).map_err(invalid_argument)?,
        None => Compression::default(),
    };
    Ok(WriteOptions {
        compression,
        row_group_size: args.row_group_size,
        created_by: CREATED_BY.into(),
    })
}

/// The producer's Arrow stream for a table.
fn table_reader(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    index: bool,
) -> PyResult<RecordBatchStreamReader> {
    if is_pandas_frame(py, data)? {
        return pandas_reader(py, data, index);
    }
    if index {
        return Err(invalid_argument("index= applies to pandas DataFrames only"));
    }
    if data.hasattr("__arrow_c_stream__")? {
        return stream_of(&data.call_method0("__arrow_c_stream__")?);
    }
    let ty = data.get_type();
    Err(PyTypeError::new_err(format!(
        "expected bytes, or a table that exports __arrow_c_stream__ (Polars, pandas, PyArrow, \
         DuckDB, ...), got {}.{}",
        ty.module()?,
        ty.qualname()?
    )))
}

fn stream_of(capsule: &Bound<'_, PyAny>) -> PyResult<RecordBatchStreamReader> {
    let capsule = capsule
        .cast::<PyCapsule>()
        .map_err(|_| PyTypeError::new_err("__arrow_c_stream__() did not return a PyCapsule"))?;
    import_stream(capsule)
}

/// Whether `data` is a pandas DataFrame (pandas is never imported for this).
fn is_pandas_frame(py: Python<'_>, data: &Bound<'_, PyAny>) -> PyResult<bool> {
    let modules = py.import("sys")?.getattr("modules")?;
    match modules.get_item("pandas") {
        Ok(pd) => data.is_instance(&pd.getattr("DataFrame")?),
        Err(_) => Ok(false),
    }
}

/// pandas: the index dropped (or kept as columns, with `index=True`), then
/// pandas' own `__arrow_c_stream__`, or `pyarrow.Table.from_pandas` when
/// that's missing (pandas < 2.2) or fails (#300, decision 5).
fn pandas_reader(
    py: Python<'_>,
    df: &Bound<'_, PyAny>,
    index: bool,
) -> PyResult<RecordBatchStreamReader> {
    let kwargs = PyDict::new(py);
    kwargs.set_item("drop", !index)?;
    let frame = df.call_method("reset_index", (), Some(&kwargs))?;
    if frame.hasattr("__arrow_c_stream__")? {
        match frame.call_method0("__arrow_c_stream__") {
            Ok(capsule) => return stream_of(&capsule),
            Err(e) if e.is_instance_of::<PyImportError>(py) => return Err(no_pyarrow(py, &e)),
            Err(_) => {} // fall back to pyarrow below
        }
    }
    let pa = py.import("pyarrow").map_err(|e| no_pyarrow(py, &e))?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("preserve_index", false)?;
    let table = pa
        .getattr("Table")?
        .call_method("from_pandas", (frame,), Some(&kwargs))?;
    stream_of(&table.call_method0("__arrow_c_stream__")?)
}

fn no_pyarrow(py: Python<'_>, cause: &PyErr) -> PyErr {
    let e = PyImportError::new_err(
        "writing a pandas DataFrame needs pyarrow (pandas uses it to export Arrow): \
         pip install pyarrow",
    );
    e.set_cause(py, Some(cause.clone_ref(py)));
    e
}

/// Plan writing `schema` as `format`: warn about each cast in one
/// `TypeCoercionWarning`, or refuse them with `strict` (#300, decision 6).
fn plan(
    py: Python<'_>,
    format: Format,
    path: &str,
    schema: &SchemaRef,
    strict: bool,
) -> PyResult<Plan> {
    let plan = Plan::new(format, schema).map_err(tables_to_py)?;
    if plan.casts().is_empty() {
        return Ok(plan);
    }
    let list = plan
        .casts()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    if strict {
        return Err(invalid_argument(format!(
            "{path}: {} can't store these columns as they are: {list} (strict=True)",
            format.name()
        )));
    }
    let msg = format!(
        "{path}: {} stores these columns cast: {list}",
        format.name()
    );
    PyErr::warn(
        py,
        &py.get_type::<TypeCoercionWarning>(),
        &CString::new(msg).map_err(|e| invalid_argument(e.to_string()))?,
        1,
    )?;
    Ok(plan)
}

// ---- encoding and uploading ---------------------------------------------------

/// Why writing a table failed.
pub(crate) enum Failed {
    Core(core::Error),
    /// The producer's stream failed.
    Input(ArrowError),
    /// Encoding failed.
    Encode(ledge_rs_tables::Error),
}

impl From<core::Error> for Failed {
    fn from(e: core::Error) -> Self {
        Self::Core(e)
    }
}

impl Failed {
    pub(crate) fn into_py(self) -> PyErr {
        match self {
            Self::Core(e) => to_py(e),
            Self::Input(e) => LedgeError::new_err(format!("reading the table to write: {e}")),
            Self::Encode(e) => tables_to_py(e),
        }
    }
}

/// Bytes written by the encoder, sent to the upload in [`PIECE`]s.
struct Pieces {
    tx: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
    buf: Vec<u8>,
}

impl Pieces {
    fn send(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let piece = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(PIECE)));
        self.tx
            .blocking_send(Ok(piece))
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))
    }
}

impl Write for Pieces {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= PIECE {
            self.send()?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Encode `input` on a blocking thread. Returns the encoded bytes as an
/// upload stream, and the encoder's result.
fn encode(
    input: TableInput,
) -> (
    core::UploadStream,
    tokio::task::JoinHandle<Result<(), Failed>>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(QUEUE);
    let encoder = runtime().spawn_blocking(move || {
        let res = encode_into(input, tx.clone());
        if let Err(e) = &res {
            // Fail the upload too, so a partial file is never stored.
            let msg = match e {
                Failed::Input(e) => e.to_string(),
                Failed::Encode(e) => e.to_string(),
                Failed::Core(e) => e.to_string(),
            };
            let _ = tx.blocking_send(Err(std::io::Error::other(msg)));
        }
        res
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|piece| (piece, rx))
    })
    .boxed();
    (stream, encoder)
}

fn encode_into(
    input: TableInput,
    tx: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
) -> Result<(), Failed> {
    let TableInput { reader, plan, opts } = input;
    let sink = Pieces {
        tx,
        buf: Vec::with_capacity(PIECE),
    };
    let mut w = TableWriter::try_new(plan, &opts, sink).map_err(Failed::Encode)?;
    for batch in reader {
        w.write(&batch.map_err(Failed::Input)?)
            .map_err(Failed::Encode)?;
    }
    let mut sink = w.finish().map_err(Failed::Encode)?;
    sink.send()
        .map_err(|e| Failed::Encode(ledge_rs_tables::Error::Write(e.to_string())))
}

/// The upload's result, unless encoding failed: then that's the cause (the
/// upload failed because its stream did).
async fn settle<T>(
    upload: core::Result<T>,
    encoder: tokio::task::JoinHandle<Result<(), Failed>>,
) -> Result<T, Failed> {
    let encoding = encoder
        .await
        .map_err(|e| Failed::Encode(ledge_rs_tables::Error::Write(e.to_string())))?;
    match (upload, encoding) {
        (_, Err(e @ (Failed::Input(_) | Failed::Encode(_)))) => Err(e),
        (Err(e), _) => Err(Failed::Core(e)),
        (Ok(v), _) => Ok(v),
    }
}

/// Write a table to `path` on `branch` (uncommitted), streaming.
pub(crate) async fn put_table(
    repo: Arc<dyn Repo>,
    branch: &str,
    path: &str,
    input: TableInput,
    opts: &core::ObjectOptions,
) -> Result<core::Entry, Failed> {
    let (stream, encoder) = encode(input);
    let upload = repo.put_stream(branch, path, stream, opts).await;
    settle(upload, encoder).await
}

/// Upload `content` as a data object (for `commit_files`), streaming tables.
pub(crate) async fn upload(repo: Arc<dyn Repo>, content: Content) -> Result<core::Entry, Failed> {
    let opts = core::ObjectOptions::default();
    match content {
        Content::Bytes(b) => Ok(repo.upload(b, &opts).await?),
        Content::Table(input) => {
            let (stream, encoder) = encode(*input);
            let upload = repo.upload_stream(stream, &opts).await;
            settle(upload, encoder).await
        }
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

/// `files` for `commit_files`: bytes or tables (`None` deletes).
pub(crate) fn contents(
    py: Python<'_>,
    files: BTreeMap<String, Option<Bound<'_, PyAny>>>,
) -> PyResult<BTreeMap<String, Option<Content>>> {
    files
        .into_iter()
        .map(|(path, data)| {
            let c = match data {
                Some(d) => Some(content(py, &path, &d, &TableArgs::default())?),
                None => None,
            };
            Ok((path, c))
        })
        .collect()
}

// ---- reading --------------------------------------------------------------------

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
