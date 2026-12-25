//! Tabular files in ledge-rs: read CSV, TSV, Parquet and JSON lines into
//! Apache Arrow, and compare two versions of a table row by row.
//!
//! The row diff is a **multiset** difference: a row that appears twice in the
//! old version and once in the new one is one removed row. Rows are compared
//! on Arrow's row format (every column, in order), so no SQL engine is
//! needed; the web UI, the CLI (`ledge diff --rows`) and Python
//! (`repo.diff_rows`) all use this crate. See design note 0009.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;

pub use arrow;
use arrow::array::{RecordBatch, UInt64Array};
use arrow::compute::{cast, concat_batches, take_record_batch};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::row::{RowConverter, SortField};
use arrow::util::display::{ArrayFormatter, FormatOptions};
use bytes::Bytes;
use ledge_rs_core::Repo;

pub mod stream;
pub mod write;

/// Largest version of a file (in bytes) that is read for a row diff.
pub const MAX_INPUT: u64 = 256 * 1024 * 1024;

/// Rows sampled to infer a CSV or JSON schema.
const INFER_ROWS: usize = 10_000;

/// Errors from reading or comparing tables.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An error from the repository (missing ref, storage, ...).
    #[error(transparent)]
    Core(#[from] ledge_rs_core::Error),
    /// The path's extension is not a known tabular format.
    #[error("{0}: not a tabular file (csv, tsv, parquet, json lines)")]
    NotTabular(String),
    /// A version is larger than [`MAX_INPUT`].
    #[error("{path}: {size} bytes is over the {MAX_INPUT}-byte limit for row diffs")]
    TooLarge {
        /// The path.
        path: String,
        /// Its size.
        size: u64,
    },
    /// The bytes don't parse as the format.
    #[error("{path}: {reason}")]
    Read {
        /// The path.
        path: String,
        /// What went wrong.
        reason: String,
    },
    /// The two versions have different columns, so rows can't be compared.
    #[error("{path}: the columns changed ({}) -> ({}); rows can't be compared", .old.join(", "), .new.join(", "))]
    SchemaChanged {
        /// The path.
        path: String,
        /// Column names in the old version.
        old: Vec<String>,
        /// Column names in the new version.
        new: Vec<String>,
    },
    /// An Arrow error while comparing, reading or writing.
    #[error("{0}")]
    Arrow(#[from] arrow::error::ArrowError),
    /// A Parquet error while reading or writing.
    #[error("{0}")]
    Parquet(#[from] parquet::errors::ParquetError),
    /// A column's type can't be stored in the format, and has no
    /// meaningful cast to one that can ([`write::Plan`]).
    #[error("column {column:?} ({data_type}) can't be written as {format}: {hint}")]
    Unsupported {
        /// The column.
        column: String,
        /// Its type.
        data_type: DataType,
        /// The format's name.
        format: &'static str,
        /// What to do instead.
        hint: String,
    },
    /// Invalid writer settings.
    #[error("{0}")]
    Write(String),
    /// A column asked for that the table doesn't have.
    #[error("{path}: no column {column:?} (columns: {})", .available.join(", "))]
    NoSuchColumn {
        /// The path.
        path: String,
        /// The column asked for.
        column: String,
        /// The table's columns.
        available: Vec<String>,
    },
}

/// Result with this crate's [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// File formats read as tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Comma-separated, with a header row.
    Csv,
    /// Tab-separated, with a header row.
    Tsv,
    /// Apache Parquet.
    Parquet,
    /// Newline-delimited JSON objects.
    Json,
}

impl Format {
    /// The format's name, for messages.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
            Self::Parquet => "Parquet",
            Self::Json => "JSON lines",
        }
    }

    /// The format to write `path` in: by its extension ([`format_of`]),
    /// and Parquet for a path with no or an unknown extension (#300).
    #[must_use]
    pub fn for_writing(path: &str) -> Self {
        format_of(path).unwrap_or(Self::Parquet)
    }
}

/// Format by file extension (`.csv`, `.tsv`, `.parquet`/`.pq`,
/// `.json`/`.jsonl`/`.ndjson`), case-insensitive.
#[must_use]
pub fn format_of(path: &str) -> Option<Format> {
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "csv" => Some(Format::Csv),
        "tsv" => Some(Format::Tsv),
        "parquet" | "pq" => Some(Format::Parquet),
        "json" | "jsonl" | "ndjson" => Some(Format::Json),
        _ => None,
    }
}

/// A table in memory: its schema and record batches.
#[derive(Clone, Debug)]
pub struct Table {
    /// Column names and types.
    pub schema: SchemaRef,
    /// The rows.
    pub batches: Vec<RecordBatch>,
}

impl Table {
    /// Number of rows.
    #[must_use]
    pub fn num_rows(&self) -> usize {
        self.batches.iter().map(RecordBatch::num_rows).sum()
    }
}

/// Read `bytes` as a table. CSV and JSON schemas are inferred from the first
/// 10,000 rows.
pub fn read(format: Format, bytes: Bytes) -> std::result::Result<Table, String> {
    let err = |e: arrow::error::ArrowError| e.to_string();
    let (schema, batches) = match format {
        Format::Csv | Format::Tsv => {
            let delim = if format == Format::Tsv { b'\t' } else { b',' };
            let fmt = arrow::csv::reader::Format::default()
                .with_header(true)
                .with_delimiter(delim);
            let (schema, _) = fmt
                .infer_schema(Cursor::new(&bytes), Some(INFER_ROWS))
                .map_err(err)?;
            let schema = Arc::new(schema);
            let reader = arrow::csv::ReaderBuilder::new(schema.clone())
                .with_format(fmt)
                .build(Cursor::new(bytes))
                .map_err(err)?;
            (schema, reader.collect::<Result<Vec<_>, _>>().map_err(err)?)
        }
        Format::Parquet => {
            let b = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes)
                .map_err(|e| e.to_string())?;
            let schema = b.schema().clone();
            let batches = b
                .build()
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(err)?;
            (schema, batches)
        }
        Format::Json => {
            let mut cur = Cursor::new(&bytes);
            let (schema, _) =
                arrow::json::reader::infer_json_schema_from_seekable(&mut cur, Some(INFER_ROWS))
                    .map_err(err)?;
            let schema = Arc::new(schema);
            let reader = arrow::json::ReaderBuilder::new(schema.clone())
                .build(Cursor::new(bytes))
                .map_err(err)?;
            (schema, reader.collect::<Result<Vec<_>, _>>().map_err(err)?)
        }
    };
    Ok(Table { schema, batches })
}

/// Read CSV, TSV or JSON lines `bytes` with a given schema instead of an
/// inferred one (Parquet carries its own schema and is read as is).
pub fn read_as(
    format: Format,
    bytes: Bytes,
    schema: SchemaRef,
) -> std::result::Result<Table, String> {
    let err = |e: arrow::error::ArrowError| e.to_string();
    let batches = match format {
        Format::Parquet => return read(format, bytes),
        Format::Csv | Format::Tsv => {
            let delim = if format == Format::Tsv { b'\t' } else { b',' };
            let fmt = arrow::csv::reader::Format::default()
                .with_header(true)
                .with_delimiter(delim);
            arrow::csv::ReaderBuilder::new(schema.clone())
                .with_format(fmt)
                .build(Cursor::new(bytes))
                .map_err(err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(err)?
        }
        Format::Json => arrow::json::ReaderBuilder::new(schema.clone())
            .with_coerce_primitive(true)
            .build(Cursor::new(bytes))
            .map_err(err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(err)?,
    };
    Ok(Table { schema, batches })
}

/// Rows only in the old version (`removed`) and only in the new one
/// (`added`), as multisets, each in file order.
#[derive(Clone, Debug)]
pub struct RowDiff {
    /// Columns of both sides (every column nullable).
    pub schema: SchemaRef,
    /// Rows in the old version that the new one doesn't have.
    pub removed: RecordBatch,
    /// Rows in the new version that the old one doesn't have.
    pub added: RecordBatch,
}

impl RowDiff {
    /// `true` if both versions hold the same rows (perhaps in another order).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.removed.num_rows() == 0 && self.added.num_rows() == 0
    }
}

/// Compare two versions of a table (`None`: the file doesn't exist on that
/// side, so every row of the other is added or removed).
///
/// Both versions must have the same column names in the same order. A
/// column whose type differs between them (for example, a CSV column
/// inferred as integers in one version and as floats in the other) is
/// compared as text.
pub fn row_diff(path: &str, old: Option<Table>, new: Option<Table>) -> Result<RowDiff> {
    let (old, new) = match (old, new) {
        (Some(o), Some(n)) => (o, n),
        (Some(o), None) => {
            let schema = relaxed(&o.schema);
            let removed = rebatch(&schema, &o)?;
            let added = RecordBatch::new_empty(schema.clone());
            return Ok(RowDiff {
                schema,
                removed,
                added,
            });
        }
        (None, Some(n)) => {
            let schema = relaxed(&n.schema);
            let added = rebatch(&schema, &n)?;
            let removed = RecordBatch::new_empty(schema.clone());
            return Ok(RowDiff {
                schema,
                removed,
                added,
            });
        }
        (None, None) => {
            let schema = Arc::new(Schema::empty());
            return Ok(RowDiff {
                removed: RecordBatch::new_empty(schema.clone()),
                added: RecordBatch::new_empty(schema.clone()),
                schema,
            });
        }
    };
    let names =
        |s: &Schema| -> Vec<String> { s.fields().iter().map(|f| f.name().clone()).collect() };
    if names(&old.schema) != names(&new.schema) {
        return Err(Error::SchemaChanged {
            path: path.to_owned(),
            old: names(&old.schema),
            new: names(&new.schema),
        });
    }
    // One schema for both sides: equal types kept, differing ones as text.
    let schema: SchemaRef = Arc::new(Schema::new(
        old.schema
            .fields()
            .iter()
            .zip(new.schema.fields())
            .map(|(a, b)| {
                let t = if a.data_type() == b.data_type() {
                    a.data_type().clone()
                } else {
                    DataType::Utf8
                };
                Field::new(a.name(), t, true)
            })
            .collect::<Vec<_>>(),
    ));
    let (old, new) = (rebatch(&schema, &old)?, rebatch(&schema, &new)?);
    let conv = RowConverter::new(
        schema
            .fields()
            .iter()
            .map(|f| SortField::new(f.data_type().clone()))
            .collect(),
    )?;
    let old_rows = conv.convert_columns(old.columns())?;
    let new_rows = conv.convert_columns(new.columns())?;
    let only_in = |a: &arrow::row::Rows, b: &arrow::row::Rows| -> Vec<u64> {
        let mut remaining: HashMap<arrow::row::Row<'_>, usize> = HashMap::new();
        for r in b {
            *remaining.entry(r).or_default() += 1;
        }
        let mut out = Vec::new();
        for (i, r) in a.iter().enumerate() {
            match remaining.get_mut(&r) {
                Some(n) if *n > 0 => *n -= 1,
                _ => out.push(i as u64),
            }
        }
        out
    };
    let removed = take_record_batch(&old, &UInt64Array::from(only_in(&old_rows, &new_rows)))?;
    let added = take_record_batch(&new, &UInt64Array::from(only_in(&new_rows, &old_rows)))?;
    Ok(RowDiff {
        schema,
        removed,
        added,
    })
}

/// `schema` with every field nullable (sides may differ in nullability).
fn relaxed(schema: &Schema) -> SchemaRef {
    Arc::new(Schema::new(
        schema
            .fields()
            .iter()
            .map(|f| Field::new(f.name(), f.data_type().clone(), true))
            .collect::<Vec<_>>(),
    ))
}

/// All of `t`'s rows in one batch with `schema` (casting columns as needed).
fn rebatch(schema: &SchemaRef, t: &Table) -> Result<RecordBatch> {
    let src = relaxed(&t.schema);
    let batches = t
        .batches
        .iter()
        .map(|b| RecordBatch::try_new(src.clone(), b.columns().to_vec()))
        .collect::<Result<Vec<_>, _>>()?;
    let one = concat_batches(&src, &batches)?;
    let columns = one
        .columns()
        .iter()
        .zip(schema.fields())
        .map(|(c, f)| {
            if c.data_type() == f.data_type() {
                Ok(c.clone())
            } else {
                cast(c, f.data_type())
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RecordBatch::try_new(schema.clone(), columns)?)
}

/// Row diff of `path` between the commits two refs point at (like
/// `Repo::diff`, uncommitted changes are not included). Each side may be
/// missing, but not both. Versions over [`MAX_INPUT`] bytes are refused.
pub async fn diff_rows(repo: &dyn Repo, left: &str, right: &str, path: &str) -> Result<RowDiff> {
    let format = format_of(path).ok_or_else(|| Error::NotTabular(path.to_owned()))?;
    let l = repo.resolve(left).await?.to_string();
    let r = repo.resolve(right).await?.to_string();
    let old = load(repo, &l, path).await?;
    let new = load(repo, &r, path).await?;
    if old.is_none() && new.is_none() {
        return Err(Error::Core(ledge_rs_core::Error::NotFound(format!(
            "{path} at {left} or {right}"
        ))));
    }
    diff_bytes(path, format, old, new)
}

/// Row diff of two versions of `path` given as bytes (`None`: absent).
///
/// For the text formats, a column inferred with different types on the two
/// sides (`1` vs `1.5`) is re-read as text on both, so values compare as
/// written rather than as cast.
pub fn diff_bytes(
    path: &str,
    format: Format,
    old: Option<Bytes>,
    new: Option<Bytes>,
) -> Result<RowDiff> {
    diff_tables(path, format, old, new)?.rows
}

/// How a table's columns changed between two versions (#48).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColumnDiff {
    /// Columns only in the new version: name and type.
    pub added: Vec<(String, String)>,
    /// Columns only in the old version: name and type.
    pub removed: Vec<(String, String)>,
    /// Columns in both whose type changed: name, old type, new type.
    /// Parquet only: the text formats' types are inferred from the values,
    /// so a column of `1` becoming `1.5` is not a schema change.
    pub retyped: Vec<(String, String, String)>,
    /// The columns both versions have are in another order.
    pub reordered: bool,
}

impl ColumnDiff {
    /// `true` if the columns are the same.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.retyped.is_empty()
            && !self.reordered
    }
}

/// The column changes from `old` to `new` (see [`ColumnDiff`]).
#[must_use]
pub fn column_diff(format: Format, old: &Schema, new: &Schema) -> ColumnDiff {
    let field = |s: &Schema, name: &str| s.fields().iter().find(|f| f.name() == name).cloned();
    let described = |f: &Field| (f.name().clone(), f.data_type().to_string());
    let added = new
        .fields()
        .iter()
        .filter(|f| field(old, f.name()).is_none())
        .map(|f| described(f))
        .collect();
    let removed = old
        .fields()
        .iter()
        .filter(|f| field(new, f.name()).is_none())
        .map(|f| described(f))
        .collect();
    let retyped = if format == Format::Parquet {
        old.fields()
            .iter()
            .filter_map(|o| {
                let n = field(new, o.name())?;
                (n.data_type() != o.data_type()).then(|| {
                    (
                        o.name().clone(),
                        o.data_type().to_string(),
                        n.data_type().to_string(),
                    )
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let common = |a: &Schema, b: &Schema| -> Vec<String> {
        a.fields()
            .iter()
            .filter(|f| field(b, f.name()).is_some())
            .map(|f| f.name().clone())
            .collect()
    };
    ColumnDiff {
        added,
        removed,
        retyped,
        reordered: common(old, new) != common(new, old),
    }
}

/// A table's diff: its columns, and its rows if they can be compared.
#[derive(Debug)]
pub struct TableDiff {
    /// Column changes (empty if a version is missing).
    pub columns: ColumnDiff,
    /// The row diff, or why rows can't be compared (for example
    /// [`Error::SchemaChanged`]).
    pub rows: Result<RowDiff>,
}

/// Like [`diff_bytes`], with the column changes too (#48). Fails only if a
/// version doesn't parse as `format`.
pub fn diff_tables(
    path: &str,
    format: Format,
    old: Option<Bytes>,
    new: Option<Bytes>,
) -> Result<TableDiff> {
    let read_err = |reason| Error::Read {
        path: path.to_owned(),
        reason,
    };
    let parse = |b: Option<Bytes>| -> Result<Option<(Table, Bytes)>> {
        b.map(|b| read(format, b.clone()).map(|t| (t, b)).map_err(read_err))
            .transpose()
    };
    let (old, new) = (parse(old)?, parse(new)?);
    let columns = match (&old, &new) {
        (Some((o, _)), Some((n, _))) => column_diff(format, &o.schema, &n.schema),
        _ => ColumnDiff::default(),
    };
    Ok(TableDiff {
        columns,
        rows: rows_of(path, format, old, new),
    })
}

fn rows_of(
    path: &str,
    format: Format,
    old: Option<(Table, Bytes)>,
    new: Option<(Table, Bytes)>,
) -> Result<RowDiff> {
    let read_err = |reason| Error::Read {
        path: path.to_owned(),
        reason,
    };
    let (old, new) = match (old, new) {
        (Some((o, ob)), Some((n, nb))) if format != Format::Parquet => {
            match text_schema(&o.schema, &n.schema) {
                Some(schema) => (
                    Some(read_as(format, ob, schema.clone()).map_err(read_err)?),
                    Some(read_as(format, nb, schema).map_err(read_err)?),
                ),
                None => (Some(o), Some(n)),
            }
        }
        (o, n) => (o.map(|x| x.0), n.map(|x| x.0)),
    };
    row_diff(path, old, new)
}

/// If both schemas have the same column names but some types differ: the
/// schema with those columns as text.
fn text_schema(a: &Schema, b: &Schema) -> Option<SchemaRef> {
    let same_names = a.fields().len() == b.fields().len()
        && a.fields()
            .iter()
            .zip(b.fields())
            .all(|(x, y)| x.name() == y.name());
    let differ = a
        .fields()
        .iter()
        .zip(b.fields())
        .any(|(x, y)| x.data_type() != y.data_type());
    (same_names && differ).then(|| {
        Arc::new(Schema::new(
            a.fields()
                .iter()
                .zip(b.fields())
                .map(|(x, y)| {
                    let t = if x.data_type() == y.data_type() {
                        x.data_type().clone()
                    } else {
                        DataType::Utf8
                    };
                    Field::new(x.name(), t, true)
                })
                .collect::<Vec<_>>(),
        ))
    })
}

/// The bytes at `reference:path` (size-checked), or `None` if absent.
async fn load(repo: &dyn Repo, reference: &str, path: &str) -> Result<Option<Bytes>> {
    let Some(entry) = repo.stat(reference, path).await? else {
        return Ok(None);
    };
    if entry.size > MAX_INPUT {
        return Err(Error::TooLarge {
            path: path.to_owned(),
            size: entry.size,
        });
    }
    Ok(repo.get(reference, path).await?)
}

/// The first `limit` rows of `batch` as display strings (`None` for null).
pub fn display_rows(batch: &RecordBatch, limit: usize) -> Result<Vec<Vec<Option<String>>>> {
    let opts = FormatOptions::default();
    let fmts = batch
        .columns()
        .iter()
        .map(|c| ArrayFormatter::try_new(c.as_ref(), &opts))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((0..batch.num_rows().min(limit))
        .map(|row| {
            batch
                .columns()
                .iter()
                .zip(&fmts)
                .map(|(c, f)| (!c.is_null(row)).then(|| f.value(row).to_string()))
                .collect()
        })
        .collect())
}

/// The rows of `batch` as JSON objects (column name to value, nulls kept).
pub fn json_rows(batch: &RecordBatch) -> Result<Vec<serde_json::Value>> {
    if batch.num_rows() == 0 {
        return Ok(Vec::new());
    }
    let mut w = arrow::json::WriterBuilder::new()
        .with_explicit_nulls(true)
        .build::<_, arrow::json::writer::JsonArray>(Vec::new());
    w.write(batch)?;
    w.finish()?;
    serde_json::from_slice(&w.into_inner())
        .map_err(|e| Error::Arrow(arrow::error::ArrowError::JsonError(e.to_string())))
}
