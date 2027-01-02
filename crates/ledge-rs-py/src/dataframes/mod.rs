//! DataFrames in and out (#300): `write_table` and `read_table`, and tables
//! as values in `put` and `commit_files`.
//!
//! - **In:** anything that exports the Arrow `PyCapsule` interface
//!   (`__arrow_c_stream__`): Polars, pandas 2.2+, PyArrow, DuckDB, ... pandas
//!   without it goes through `pyarrow.Table.from_pandas`. This module
//!   recognizes the input and plans the casts its format needs.
//! - **Encoding** ([`encode`]) runs on a blocking thread with the GIL
//!   released, pulling one record batch at a time from the producer and
//!   streaming the encoded file into the upload, so memory stays bounded.
//! - **Out:** `read_table` returns a [`TableReader`] ([`reader`]), which
//!   exports `__arrow_c_stream__` and streams the file's batches from storage.

use std::ffi::CString;

use ledge_rs_tables::Format;
use ledge_rs_tables::arrow::array::RecordBatchReader;
use ledge_rs_tables::arrow::datatypes::SchemaRef;
use ledge_rs_tables::arrow::ffi_stream::RecordBatchStreamReader;
use ledge_rs_tables::write::{Compression, Plan, WriteOptions};
use pyo3::exceptions::{PyImportError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyDict};

use crate::arrow_ffi::import_stream;
use crate::errors::{TypeCoercionWarning, invalid_argument};
use crate::row_diff::tables_to_py;

pub(crate) mod encode;
mod reader;

pub(crate) use encode::TableError;
pub(crate) use reader::{TableReader, read_parquet_tables, read_table};

/// The Parquet footer's `created_by`: fixed, with no version, so upgrading
/// ledge never turns unchanged data into a change (#300, decision 4).
const CREATED_BY: &str = "ledge-rs-py";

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

/// A table to encode: the producer's stream, and how to write it.
pub(crate) struct TableInput {
    pub(super) reader: RecordBatchStreamReader,
    pub(super) plan: Plan,
    pub(super) opts: WriteOptions,
}

/// `data` as a table to encode for `path` (#300, decisions 2 and 5: Arrow
/// streams, and pandas with its index handled). Bytes are
/// [`content`](crate::content::content)'s job.
pub(crate) fn table(
    py: Python<'_>,
    path: &str,
    data: &Bound<'_, PyAny>,
    args: &TableArgs,
) -> PyResult<TableInput> {
    let format = Format::for_writing(path);
    let opts = write_options(format, args)?;
    let reader = table_reader(py, data, args.index)?;
    let plan = plan(py, format, path, &reader.schema(), args.strict)?;
    Ok(TableInput { reader, plan, opts })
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
