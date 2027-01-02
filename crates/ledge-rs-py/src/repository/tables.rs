//! DataFrames in and out (#300) and row-level diffs (feature `tables`).

use std::collections::BTreeMap;

use ledge_rs_core as core;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;

use super::Repository;
use crate::content::{self, Content};
use crate::dataframes::{self, TableArgs, TableReader};
use crate::row_diff::{RowDiff, Rows, tables_to_py};
use crate::runtime;

#[pymethods]
impl Repository {
    /// Write a table (a DataFrame) to `path` on `branch` (uncommitted until
    /// `commit`).
    ///
    /// `data` is anything that exports the Arrow `PyCapsule` interface
    /// (`__arrow_c_stream__`): a Polars, pandas (2.2+, or older with
    /// pyarrow installed), PyArrow or DuckDB table. It is streamed: one
    /// record batch at a time is encoded and uploaded, with the GIL released.
    ///
    /// The format comes from the extension: `.csv`, `.tsv`,
    /// `.json`/`.jsonl`/`.ndjson` (JSON lines), and Parquet for `.parquet`
    /// and any other path. Parquet is Snappy-compressed unless
    /// `compression` is `"none"`, `"gzip"`, `"lz4"`, `"zstd"` or
    /// `"brotli"` (with an optional `compression_level`); `row_group_size`
    /// sets its rows per row group.
    ///
    /// The same data with the same settings gives the same bytes, so writing
    /// it again changes nothing. Row and column order are kept as they are.
    ///
    /// A pandas index is dropped unless `index=True` (then it is written as
    /// columns). A column the format can't store is cast (a list column in
    /// CSV becomes JSON text) with a `TypeCoercionWarning`; `strict=True`
    /// raises instead. Types with no meaningful cast (unions) raise.
    #[pyo3(signature = (
        branch, path, data, *, compression = None, compression_level = None,
        row_group_size = None, index = false, strict = false, content_type = None,
        metadata = None
    ))]
    #[allow(clippy::too_many_arguments)] // Python keyword arguments
    fn write_table(
        &self,
        py: Python<'_>,
        branch: &str,
        path: &str,
        data: &Bound<'_, PyAny>,
        compression: Option<String>,
        compression_level: Option<i32>,
        row_group_size: Option<usize>,
        index: bool,
        strict: bool,
        content_type: Option<String>,
        metadata: Option<BTreeMap<String, String>>,
    ) -> PyResult<()> {
        if content::bytes_like(data).is_some() {
            return Err(PyTypeError::new_err(
                "write_table takes a table (DataFrame); use put for bytes",
            ));
        }
        let args = TableArgs {
            compression,
            compression_level,
            row_group_size,
            index,
            strict,
        };
        let table = dataframes::table(py, path, data, &args)?;
        let opts = core::ObjectOptions {
            content_type,
            metadata: metadata.unwrap_or_default(),
        };
        self.put_content(py, branch, path, Content::Table(Box::new(table)), &opts)
    }

    /// Read the table at `path` on `reference` (a branch, tag, commit id or
    /// expression such as `main~3`), pinned to the commit it resolves to:
    /// uncommitted changes on a branch are not read.
    ///
    /// Returns a `TableReader`: pass it to `polars.DataFrame(...)`,
    /// `pyarrow.table(...)` (then `.to_pandas()`), `duckdb.from_arrow(...)`
    /// or anything else that takes an Arrow stream. Rows stream from storage
    /// as they are consumed. The format comes from the extension, as for
    /// `write_table`. With `columns`, only those columns, in that order; for
    /// Parquet, only their bytes are fetched (ranged reads).
    #[pyo3(signature = (reference, path, *, columns = None))]
    fn read_table(
        &self,
        py: Python<'_>,
        reference: &str,
        path: &str,
        columns: Option<Vec<String>>,
    ) -> PyResult<TableReader> {
        dataframes::read_table(py, self.inner.clone(), reference, path, columns)
    }

    /// Internal: open one or more Parquet files at `reference` as a streaming
    /// `TableReader` with optional column projection and row limit.
    #[pyo3(name = "_open_parquet_stream", signature = (reference, paths, *, columns = None, limit = None))]
    fn open_parquet_stream(
        &self,
        py: Python<'_>,
        reference: &str,
        paths: Vec<String>,
        columns: Option<Vec<String>>,
        limit: Option<usize>,
    ) -> PyResult<TableReader> {
        dataframes::read_parquet_tables(py, self.inner.clone(), reference, paths, columns, limit)
    }

    /// Lazily scan one Parquet file or all Parquet files under a prefix at
    /// `reference` as a `polars.LazyFrame`.
    ///
    /// Resolves `reference` once so multi-file scans read a single consistent
    /// snapshot even if the branch moves before `collect()`. When direct reads
    /// are available (embedded `local`/`s3`/`azure`, or a `ledge-server` with
    /// direct reads enabled), passes the resolved URLs directly to
    /// `polars.scan_parquet(..., glob=False, hive_partitioning=False)` for
    /// native Rust projection, predicate pushdown, and HTTP `Range` row-group
    /// pruning.
    ///
    /// When direct reads are unavailable (`in_memory`, a server without direct
    /// reads, or `direct="never"`), falls back to a Polars IO plugin backed by
    /// `ledge-rs-tables` streaming reads, pushing column projection and row
    /// limits down to Rust (`storage_options` only applies to direct-read URLs).
    /// With `plain=True`, requests plain bucket URIs (`s3://…` / `az://…`) and
    /// never falls back silently if disabled.
    #[pyo3(signature = (reference, path_or_prefix, *, plain = false, storage_options = None))]
    fn scan_parquet(
        slf: &Bound<'_, Self>,
        py: Python<'_>,
        reference: &str,
        path_or_prefix: &str,
        plain: bool,
        storage_options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let scan = py.import("ledgers._scan")?;
        let kwargs = pyo3::types::PyDict::new(py);
        kwargs.set_item("plain", plain)?;
        kwargs.set_item("storage_options", storage_options)?;
        Ok(scan
            .getattr("scan_parquet")?
            .call((slf, reference, path_or_prefix), Some(&kwargs))?
            .unbind())
    }

    /// Lazily scan one Parquet file or all Parquet files under a prefix at
    /// `reference` as a `duckdb.DuckDBPyRelation`.
    ///
    /// Resolves `reference` once for snapshot isolation. Uses direct-read URLs
    /// via `connection.read_parquet(urls)` when available (defaulting to the
    /// `duckdb` module), and falls back to `connection.from_arrow(...)` over
    /// `ledge-rs-tables` streaming reads otherwise.
    #[pyo3(signature = (reference, path_or_prefix, *, connection = None, plain = false))]
    fn scan_duckdb(
        slf: &Bound<'_, Self>,
        py: Python<'_>,
        reference: &str,
        path_or_prefix: &str,
        connection: Option<&Bound<'_, PyAny>>,
        plain: bool,
    ) -> PyResult<Py<PyAny>> {
        let scan = py.import("ledgers._scan")?;
        let kwargs = pyo3::types::PyDict::new(py);
        kwargs.set_item("connection", connection)?;
        kwargs.set_item("plain", plain)?;
        Ok(scan
            .getattr("scan_duckdb")?
            .call((slf, reference, path_or_prefix), Some(&kwargs))?
            .unbind())
    }

    /// Row-level diff of a tabular file (CSV, TSV, Parquet, JSON lines)
    /// between the commits `left` and `right` point at: the rows only in
    /// `left` (`removed`) and only in `right` (`added`), as multisets.
    fn diff_rows(&self, py: Python<'_>, left: &str, right: &str, path: &str) -> PyResult<RowDiff> {
        let repo = self.inner.clone();
        let d = py
            .detach(|| runtime().block_on(ledge_rs_tables::diff_rows(&*repo, left, right, path)))
            .map_err(tables_to_py)?;
        Ok(RowDiff {
            columns: d.schema.fields().iter().map(|f| f.name().clone()).collect(),
            removed: Rows { batch: d.removed },
            added: Rows { batch: d.added },
        })
    }
}
