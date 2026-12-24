//! `ledgers.RowDiff` and `ledgers.Rows`: row-level diffs of tables, exported as
//! Arrow streams (feature `tables`).

use pyo3::prelude::*;
use pyo3::types::{PyIterator, PyList};

use crate::errors::{LedgeError, invalid_argument, to_py};
use crate::rows;

#[cfg(feature = "tables")]
pub(crate) fn tables_to_py(e: ledge_rs_tables::Error) -> PyErr {
    match e {
        ledge_rs_tables::Error::Core(e) => to_py(e),
        ledge_rs_tables::Error::Arrow(e) => LedgeError::new_err(e.to_string()),
        ledge_rs_tables::Error::Parquet(e) => LedgeError::new_err(e.to_string()),
        e => invalid_argument(e.to_string()),
    }
}

#[cfg(feature = "tables")]
/// The result of `Repository.diff_rows`: rows only in the old version
/// (`removed`) and only in the new one (`added`), as multisets.
#[pyclass(module = "ledgers", frozen)]
pub(crate) struct RowDiff {
    pub(crate) columns: Vec<String>,
    pub(crate) removed: Rows,
    pub(crate) added: Rows,
}

#[cfg(feature = "tables")]
#[pymethods]
impl RowDiff {
    /// Column names (both sides have the same columns).
    #[getter]
    fn columns(&self) -> Vec<String> {
        self.columns.clone()
    }
    /// Rows only in the old version.
    #[getter]
    fn removed(&self) -> Rows {
        self.removed.clone()
    }
    /// Rows only in the new version.
    #[getter]
    fn added(&self) -> Rows {
        self.added.clone()
    }
    fn __bool__(&self) -> bool {
        self.removed.batch.num_rows() > 0 || self.added.batch.num_rows() > 0
    }
    fn __repr__(&self) -> String {
        format!(
            "RowDiff(columns={:?}, removed={}, added={})",
            self.columns,
            self.removed.batch.num_rows(),
            self.added.batch.num_rows()
        )
    }
}

#[cfg(feature = "tables")]
/// Rows of a table, exported through the Arrow `PyCapsule` interface: pass
/// it to `polars.DataFrame(...)`, `pyarrow.table(...)` or `DuckDB`, or call
/// `to_pylist()`.
#[pyclass(module = "ledgers", frozen)]
#[derive(Clone)]
pub(crate) struct Rows {
    pub(crate) batch: ledge_rs_tables::arrow::array::RecordBatch,
}

#[cfg(feature = "tables")]
#[pymethods]
impl Rows {
    /// Column names.
    #[getter]
    fn columns(&self) -> Vec<String> {
        self.batch
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect()
    }
    fn __len__(&self) -> usize {
        self.batch.num_rows()
    }
    fn __bool__(&self) -> bool {
        self.batch.num_rows() > 0
    }
    /// The rows as dicts (see `to_pylist`).
    fn __iter__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyIterator>> {
        rows::to_pylist(py, &self.batch)?.try_iter()
    }
    /// The rows as a list of dicts of native Python values: `datetime`
    /// objects for dates and timestamps, `bytes`, `decimal.Decimal`, nested
    /// lists and dicts. Timestamps with a time zone are aware datetimes in
    /// UTC, `float` keeps NaN and infinity, and maps become lists of
    /// `(key, value)` tuples.
    fn to_pylist<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        rows::to_pylist(py, &self.batch)
    }
    /// Arrow `PyCapsule` interface: a stream with one record batch.
    #[pyo3(signature = (requested_schema = None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, pyo3::types::PyCapsule>> {
        use ledge_rs_tables::arrow::array::RecordBatchIterator;
        use ledge_rs_tables::arrow::ffi_stream::FFI_ArrowArrayStream;
        // A requested schema is a hint; returning ours is allowed.
        let _ = requested_schema;
        let reader = RecordBatchIterator::new(vec![Ok(self.batch.clone())], self.batch.schema());
        let stream = FFI_ArrowArrayStream::new(Box::new(reader));
        // Consumers move the stream out (leaving `release` null), so dropping
        // the boxed struct with the capsule is safe either way.
        pyo3::types::PyCapsule::new_with_value(py, stream, c"arrow_array_stream")
    }
    fn __repr__(&self) -> String {
        format!(
            "Rows(columns={:?}, len={})",
            self.columns(),
            self.batch.num_rows()
        )
    }
}
