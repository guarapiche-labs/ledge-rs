//! Writing tables: Arrow record batches encoded as Parquet, CSV, TSV or JSON
//! lines (#300).
//!
//! - **Deterministic:** the same rows, columns and settings give the same
//!   bytes, however the producer split them into batches. Parquet's pages and
//!   row groups are cut at positions that depend only on the row index,
//!   because batches are re-cut into [`CHUNK_ROWS`]-row chunks before the
//!   writer sees them. The footer's `created_by` is fixed
//!   ([`WriteOptions::created_by`]), so a new writer version doesn't turn
//!   unchanged data into a change.
//! - **Casts:** a column type the format can't store is cast to one it can,
//!   and the [`Plan`] lists each cast so the caller can warn about it. A type
//!   with no meaningful cast is an [`Error::Unsupported`].
//! - **Streaming:** [`TableWriter`] encodes batch by batch into any
//!   [`Write`] sink, so memory stays bounded by one chunk (plus, for
//!   Parquet, one row group's encoded pages).

use std::io::Write;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, RecordBatch, StringBuilder};
use arrow::compute::{cast, concat_batches};
use arrow::datatypes::{DataType, FieldRef, IntervalUnit, Schema, SchemaRef};
use arrow::json::writer::{EncoderOptions, make_encoder};
use parquet::arrow::ArrowWriter;
use parquet::basic::{BrotliLevel, Compression as PqCompression, GzipLevel, ZstdLevel};
use parquet::file::properties::WriterProperties;

use crate::{Error, Format, Result};

/// Batches are re-cut into chunks of this many rows before Parquet encodes
/// them: a multiple of the writer's mini-batch (1,024 rows), so page
/// boundaries depend only on row positions.
pub const CHUNK_ROWS: usize = 8192;

/// Parquet compression.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Compression {
    /// No compression.
    None,
    /// Snappy (the default): fast, and read by every engine.
    #[default]
    Snappy,
    /// Gzip, with an optional level (0–9).
    Gzip(Option<u32>),
    /// LZ4 (raw).
    Lz4,
    /// Zstandard, with an optional level (1–22).
    Zstd(Option<i32>),
    /// Brotli, with an optional level (0–11).
    Brotli(Option<u32>),
}

impl Compression {
    /// Parse a name (`none`, `snappy`, `gzip`, `lz4`, `zstd`, `brotli`,
    /// case-insensitive) and an optional level.
    pub fn parse(name: &str, level: Option<i32>) -> std::result::Result<Self, String> {
        let unsigned = |l: i32| u32::try_from(l).map_err(|_| format!("level {l} is negative"));
        let c = match name.to_ascii_lowercase().as_str() {
            "none" | "uncompressed" => Self::None,
            "snappy" => Self::Snappy,
            "lz4" => Self::Lz4,
            "gzip" => Self::Gzip(level.map(unsigned).transpose()?),
            "zstd" => Self::Zstd(level),
            "brotli" => Self::Brotli(level.map(unsigned).transpose()?),
            other => {
                return Err(format!(
                    "unknown compression {other:?} (none, snappy, gzip, lz4, zstd, brotli)"
                ));
            }
        };
        if level.is_some() && matches!(c, Self::None | Self::Snappy | Self::Lz4) {
            return Err(format!("{name} has no compression level"));
        }
        Ok(c)
    }

    fn to_parquet(self) -> std::result::Result<PqCompression, String> {
        let e = |e: parquet::errors::ParquetError| e.to_string();
        Ok(match self {
            Self::None => PqCompression::UNCOMPRESSED,
            Self::Snappy => PqCompression::SNAPPY,
            Self::Lz4 => PqCompression::LZ4_RAW,
            Self::Gzip(l) => PqCompression::GZIP(match l {
                Some(l) => GzipLevel::try_new(l).map_err(e)?,
                None => GzipLevel::default(),
            }),
            Self::Zstd(l) => PqCompression::ZSTD(match l {
                Some(l) => ZstdLevel::try_new(l).map_err(e)?,
                None => ZstdLevel::default(),
            }),
            Self::Brotli(l) => PqCompression::BROTLI(match l {
                Some(l) => BrotliLevel::try_new(l).map_err(e)?,
                None => BrotliLevel::default(),
            }),
        })
    }
}

/// How to write a table.
#[derive(Clone, Debug)]
pub struct WriteOptions {
    /// Parquet compression (ignored by the text formats).
    pub compression: Compression,
    /// Rows per Parquet row group; `None` keeps the writer's default (1,048,576).
    pub row_group_size: Option<usize>,
    /// The Parquet footer's `created_by`. Keep it fixed (no version), so a
    /// new writer doesn't change the bytes of unchanged data.
    pub created_by: String,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            compression: Compression::default(),
            row_group_size: None,
            created_by: "ledge-rs".into(),
        }
    }
}

/// What happens to one column.
#[derive(Clone, Debug, PartialEq)]
enum Step {
    Keep,
    /// An Arrow cast to this type.
    Cast(DataType),
    /// Each value as JSON text (nested columns in CSV).
    JsonText,
}

/// A cast the format needs: report it to the user.
#[derive(Clone, Debug, PartialEq)]
pub struct Cast {
    /// The column.
    pub column: String,
    /// Its type in the input.
    pub from: DataType,
    /// What it's written as, e.g. `Int64` or `JSON text (Utf8)`.
    pub to: String,
}

impl std::fmt::Display for Cast {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "column {:?}: {} → {}", self.column, self.from, self.to)
    }
}

/// How an input schema is written in a format: the casts it needs, and
/// the schema actually written.
#[derive(Clone, Debug)]
pub struct Plan {
    format: Format,
    steps: Vec<Step>,
    output: SchemaRef,
    casts: Vec<Cast>,
}

impl Plan {
    /// Plan writing `schema` as `format`. Fails with [`Error::Unsupported`]
    /// for a column whose type the format can't store and that has no
    /// meaningful cast (a union, say).
    pub fn new(format: Format, schema: &Schema) -> Result<Self> {
        let mut steps = Vec::new();
        let mut fields = Vec::new();
        let mut casts = Vec::new();
        for f in schema.fields() {
            let step = step_for(format, f)?;
            let out = match &step {
                Step::Keep => f.clone(),
                Step::Cast(t) => {
                    casts.push(Cast {
                        column: f.name().clone(),
                        from: f.data_type().clone(),
                        to: t.to_string(),
                    });
                    Arc::new(f.as_ref().clone().with_data_type(t.clone()))
                }
                Step::JsonText => {
                    casts.push(Cast {
                        column: f.name().clone(),
                        from: f.data_type().clone(),
                        to: "JSON text (Utf8)".into(),
                    });
                    Arc::new(f.as_ref().clone().with_data_type(DataType::Utf8))
                }
            };
            fields.push(out);
            steps.push(step);
        }
        let output = Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()));
        Ok(Self {
            format,
            steps,
            output,
            casts,
        })
    }

    /// The casts this plan applies, in column order.
    #[must_use]
    pub fn casts(&self) -> &[Cast] {
        &self.casts
    }

    /// The schema written.
    #[must_use]
    pub fn output_schema(&self) -> &SchemaRef {
        &self.output
    }

    /// Apply the casts to one batch of the input schema.
    pub fn apply(&self, batch: &RecordBatch) -> Result<RecordBatch> {
        if self.casts.is_empty() {
            return Ok(batch.clone());
        }
        let cols = batch
            .columns()
            .iter()
            .zip(&self.steps)
            .zip(batch.schema().fields())
            .map(|((a, step), f)| match step {
                Step::Keep => Ok(a.clone()),
                Step::Cast(t) => Ok(cast(a, t)?),
                Step::JsonText => json_text(f, a),
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(RecordBatch::try_new(self.output.clone(), cols)?)
    }
}

fn step_for(format: Format, f: &FieldRef) -> Result<Step> {
    let t = f.data_type();
    let unsupported = |hint: &str| Error::Unsupported {
        column: f.name().clone(),
        data_type: t.clone(),
        format: format.name(),
        hint: hint.into(),
    };
    if contains(t, &|t| matches!(t, DataType::Union(..))) {
        return Err(unsupported(
            "no format stores unions; split the column by variant",
        ));
    }
    Ok(match format {
        Format::Parquet => {
            if contains(t, &|t| {
                matches!(t, DataType::Interval(IntervalUnit::MonthDayNano))
            }) {
                return Err(unsupported(
                    "Parquet can't store month-day-nanosecond intervals; write .jsonl or .csv",
                ));
            }
            match t {
                // Parquet stores the values; reading gives them back decoded,
                // so say so instead of changing the type silently.
                DataType::RunEndEncoded(_, values) => Step::Cast(values.data_type().clone()),
                _ if contains(t, &|t| matches!(t, DataType::RunEndEncoded(..))) => {
                    return Err(unsupported(
                        "run-end encoding inside a nested column; decode it first",
                    ));
                }
                _ => Step::Keep,
            }
        }
        Format::Csv | Format::Tsv => {
            if is_nested(t) {
                Step::JsonText
            } else {
                Step::Keep
            }
        }
        Format::Json => Step::Keep,
    })
}

/// Whether `t` or any type nested in it matches.
fn contains(t: &DataType, pred: &dyn Fn(&DataType) -> bool) -> bool {
    if pred(t) {
        return true;
    }
    match t {
        DataType::List(f)
        | DataType::LargeList(f)
        | DataType::ListView(f)
        | DataType::LargeListView(f)
        | DataType::FixedSizeList(f, _)
        | DataType::Map(f, _) => contains(f.data_type(), pred),
        DataType::Struct(fs) => fs.iter().any(|f| contains(f.data_type(), pred)),
        DataType::Union(fs, _) => fs.iter().any(|(_, f)| contains(f.data_type(), pred)),
        DataType::Dictionary(_, v) => contains(v, pred),
        DataType::RunEndEncoded(_, v) => contains(v.data_type(), pred),
        _ => false,
    }
}

/// Lists, structs and maps (also behind a dictionary or run-end encoding):
/// what CSV can't hold in a cell.
fn is_nested(t: &DataType) -> bool {
    match t {
        DataType::Dictionary(_, v) => is_nested(v),
        DataType::RunEndEncoded(_, v) => is_nested(v.data_type()),
        t => t.is_nested(),
    }
}

/// Each value of `a` as JSON text; nulls stay null.
fn json_text(f: &FieldRef, a: &ArrayRef) -> Result<ArrayRef> {
    let opts = EncoderOptions::default();
    let mut enc = make_encoder(f, a.as_ref(), &opts)?;
    let mut out = StringBuilder::with_capacity(a.len(), a.len() * 8);
    let mut buf = Vec::new();
    for i in 0..a.len() {
        if a.is_null(i) {
            out.append_null();
        } else {
            buf.clear();
            enc.encode(i, &mut buf);
            out.append_value(String::from_utf8_lossy(&buf));
        }
    }
    Ok(Arc::new(out.finish()))
}

enum Encoder<W: Write + Send> {
    Parquet(Box<ArrowWriter<W>>),
    Csv(Box<arrow::csv::Writer<W>>),
    Json(Box<arrow::json::LineDelimitedWriter<W>>),
}

/// Encodes record batches of one schema into a sink, following a [`Plan`].
pub struct TableWriter<W: Write + Send> {
    plan: Plan,
    enc: Encoder<W>,
    /// Parquet only: rows waiting for a full chunk.
    pending: Vec<RecordBatch>,
    pending_rows: usize,
    wrote: bool,
}

impl<W: Write + Send> TableWriter<W> {
    /// A writer of `plan`'s format into `sink`.
    pub fn try_new(plan: Plan, opts: &WriteOptions, sink: W) -> Result<Self> {
        let schema = plan.output.clone();
        let enc = match plan.format {
            Format::Parquet => {
                let mut props = WriterProperties::builder()
                    .set_created_by(opts.created_by.clone())
                    .set_compression(opts.compression.to_parquet().map_err(Error::Write)?);
                if let Some(n) = opts.row_group_size {
                    if n == 0 {
                        return Err(Error::Write("row_group_size must be positive".into()));
                    }
                    props = props.set_max_row_group_row_count(Some(n));
                }
                Encoder::Parquet(Box::new(ArrowWriter::try_new(
                    sink,
                    schema,
                    Some(props.build()),
                )?))
            }
            Format::Csv | Format::Tsv => {
                let delim = if plan.format == Format::Tsv {
                    b'\t'
                } else {
                    b','
                };
                Encoder::Csv(Box::new(
                    arrow::csv::WriterBuilder::new()
                        .with_header(true)
                        .with_delimiter(delim)
                        .build(sink),
                ))
            }
            Format::Json => Encoder::Json(Box::new(arrow::json::LineDelimitedWriter::new(sink))),
        };
        Ok(Self {
            plan,
            enc,
            pending: Vec::new(),
            pending_rows: 0,
            wrote: false,
        })
    }

    /// Encode one batch of the plan's input schema.
    pub fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        let batch = self.plan.apply(batch)?;
        match &mut self.enc {
            Encoder::Parquet(_) => {
                self.pending_rows += batch.num_rows();
                self.pending.push(batch);
                while self.pending_rows >= CHUNK_ROWS {
                    let chunk = self.take(CHUNK_ROWS)?;
                    self.write_encoded(&chunk)?;
                }
                Ok(())
            }
            _ => self.write_encoded(&batch),
        }
    }

    /// The first `n` pending rows, as one batch.
    fn take(&mut self, n: usize) -> Result<RecordBatch> {
        let mut parts = Vec::new();
        let mut need = n;
        while need > 0 {
            let b = self.pending.remove(0);
            if b.num_rows() <= need {
                need -= b.num_rows();
                parts.push(b);
            } else {
                parts.push(b.slice(0, need));
                self.pending.insert(0, b.slice(need, b.num_rows() - need));
                need = 0;
            }
        }
        self.pending_rows -= n;
        if parts.len() == 1 {
            return Ok(parts.pop().expect("one part"));
        }
        Ok(concat_batches(&self.plan.output, &parts)?)
    }

    fn write_encoded(&mut self, batch: &RecordBatch) -> Result<()> {
        self.wrote = true;
        match &mut self.enc {
            Encoder::Parquet(w) => w.write(batch)?,
            Encoder::Csv(w) => w.write(batch)?,
            Encoder::Json(w) => w.write(batch)?,
        }
        Ok(())
    }

    /// Write what's left, the footer if any, and return the sink.
    pub fn finish(mut self) -> Result<W> {
        if self.pending_rows > 0 {
            let rest = self.take(self.pending_rows)?;
            self.write_encoded(&rest)?;
        }
        if !self.wrote && matches!(self.enc, Encoder::Csv(_)) {
            // An empty table still gets its header row.
            let empty = RecordBatch::new_empty(self.plan.output.clone());
            self.write_encoded(&empty)?;
        }
        Ok(match self.enc {
            Encoder::Parquet(w) => w.into_inner()?,
            Encoder::Csv(w) => w.into_inner(),
            Encoder::Json(mut w) => {
                w.finish()?;
                w.into_inner()
            }
        })
    }
}

/// Encode `batches` (all of `schema`) as `format` into a byte vector.
pub fn write_all(
    format: Format,
    schema: &Schema,
    batches: &[RecordBatch],
    opts: &WriteOptions,
) -> Result<(Vec<u8>, Vec<Cast>)> {
    let plan = Plan::new(format, schema)?;
    let casts = plan.casts().to_vec();
    let mut w = TableWriter::try_new(plan, opts, Vec::new())?;
    for b in batches {
        w.write(b)?;
    }
    Ok((w.finish()?, casts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Int32Array, Int64Array, ListArray, RunArray, StringArray};
    use arrow::datatypes::Field;
    use arrow::datatypes::Int32Type;

    fn table(n: i64) -> (SchemaRef, RecordBatch) {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
        ]));
        let ids = Int64Array::from_iter_values(0..n);
        let names = StringArray::from_iter((0..n).map(|i| (i % 7 != 0).then(|| format!("n{i}"))));
        let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(ids), Arc::new(names)]).unwrap();
        (schema, b)
    }

    /// Split `b` into batches of the given sizes (the rest in the last one).
    fn split(b: &RecordBatch, sizes: &[usize]) -> Vec<RecordBatch> {
        let mut out = Vec::new();
        let mut at = 0;
        for &s in sizes {
            let s = s.min(b.num_rows() - at);
            out.push(b.slice(at, s));
            at += s;
        }
        out.push(b.slice(at, b.num_rows() - at));
        out
    }

    #[test]
    fn the_same_rows_give_the_same_bytes_however_they_are_batched() {
        let (schema, b) = table(50_000);
        let opts = WriteOptions {
            row_group_size: Some(20_000),
            ..WriteOptions::default()
        };
        for format in [Format::Parquet, Format::Csv, Format::Tsv, Format::Json] {
            let (one, _) = write_all(format, &schema, std::slice::from_ref(&b), &opts).unwrap();
            for sizes in [&[1, 999, 7000][..], &[8192, 8193], &[3; 100], &[49_999]] {
                let (many, _) = write_all(format, &schema, &split(&b, sizes), &opts).unwrap();
                assert!(
                    one == many,
                    "{format:?}: batching {sizes:?} changed the bytes"
                );
            }
        }
    }

    #[test]
    fn parquet_round_trips_with_a_fixed_created_by() {
        let (schema, b) = table(10);
        let opts = WriteOptions {
            created_by: "ledge-rs-py".into(),
            ..WriteOptions::default()
        };
        let (bytes, casts) =
            write_all(Format::Parquet, &schema, std::slice::from_ref(&b), &opts).unwrap();
        assert_eq!(casts.len(), 0);
        let r = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
            bytes::Bytes::from(bytes),
        )
        .unwrap();
        assert_eq!(
            r.metadata().file_metadata().created_by(),
            Some("ledge-rs-py")
        );
        let got: Vec<RecordBatch> = r.build().unwrap().map(Result::unwrap).collect();
        assert_eq!(concat_batches(&schema, &got).unwrap(), b);
    }

    #[test]
    fn compression_is_applied_and_parsed() {
        let (schema, b) = table(1000);
        for (name, level, want) in [
            ("zstd", Some(3), "ZSTD"),
            ("gzip", None, "GZIP"),
            ("none", None, "UNCOMPRESSED"),
            ("Snappy", None, "SNAPPY"),
        ] {
            let opts = WriteOptions {
                compression: Compression::parse(name, level).unwrap(),
                ..WriteOptions::default()
            };
            let (bytes, _) =
                write_all(Format::Parquet, &schema, std::slice::from_ref(&b), &opts).unwrap();
            let r = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
                bytes::Bytes::from(bytes),
            )
            .unwrap();
            let c = r.metadata().row_group(0).column(0).compression();
            assert!(c.to_string().starts_with(want), "{name}: {c}");
        }
        assert!(Compression::parse("lzo", None).is_err());
        assert!(Compression::parse("snappy", Some(1)).is_err());
    }

    #[test]
    fn csv_writes_nested_columns_as_json_text_and_reports_it() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "tags",
            DataType::List(Arc::new(Field::new_list_field(DataType::Int32, true))),
            true,
        )]));
        let list = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
            Some(vec![Some(1), Some(2)]),
            None,
            Some(vec![]),
        ]);
        let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(list)]).unwrap();
        let (bytes, casts) =
            write_all(Format::Csv, &schema, &[b], &WriteOptions::default()).unwrap();
        // A null in a one-column row is quoted, so it is not read as a blank line.
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "tags\n\"[1,2]\"\n\"\"\n[]\n"
        );
        assert_eq!(casts.len(), 1);
        assert_eq!(
            casts[0].to_string(),
            "column \"tags\": List(Int32) → JSON text (Utf8)"
        );
        // JSON lines and Parquet store lists as they are.
        assert_eq!(Plan::new(Format::Json, &schema).unwrap().casts().len(), 0);
        assert_eq!(
            Plan::new(Format::Parquet, &schema).unwrap().casts().len(),
            0
        );
    }

    #[test]
    fn parquet_decodes_run_end_encoding_and_reports_it() {
        let ree = RunArray::<Int32Type>::try_new(
            &Int32Array::from(vec![2, 3]),
            &Int64Array::from(vec![7, 9]),
        )
        .unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "r",
            ree.data_type().clone(),
            true,
        )]));
        let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(ree)]).unwrap();
        let (bytes, casts) =
            write_all(Format::Parquet, &schema, &[b], &WriteOptions::default()).unwrap();
        assert_eq!(casts.len(), 1);
        assert_eq!(casts[0].to, "Int64");
        let r = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
            bytes::Bytes::from(bytes),
        )
        .unwrap();
        let got: Vec<RecordBatch> = r.build().unwrap().map(Result::unwrap).collect();
        let col = got[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(col.values(), &[7, 7, 9]);
    }

    #[test]
    fn types_without_a_meaningful_cast_are_refused_by_name() {
        let union = DataType::Union(
            arrow::datatypes::UnionFields::try_new(
                vec![0, 1],
                vec![
                    Field::new("i", DataType::Int64, false),
                    Field::new("s", DataType::Utf8, false),
                ],
            )
            .unwrap(),
            arrow::datatypes::UnionMode::Sparse,
        );
        let mdn = DataType::Interval(IntervalUnit::MonthDayNano);
        for (t, format, ok) in [
            (union.clone(), Format::Parquet, false),
            (union.clone(), Format::Csv, false),
            (union, Format::Json, false),
            (mdn.clone(), Format::Parquet, false),
            (mdn.clone(), Format::Csv, true),
            (mdn, Format::Json, true),
        ] {
            let schema = Schema::new(vec![Field::new("u", t.clone(), true)]);
            match Plan::new(format, &schema) {
                Ok(_) => assert!(ok, "{t} as {format:?} should be refused"),
                Err(e) => {
                    assert!(!ok, "{t} as {format:?}: {e}");
                    assert!(e.to_string().contains("\"u\""), "{e}");
                }
            }
        }
    }

    #[test]
    fn an_empty_csv_still_has_its_header() {
        let (schema, _) = table(0);
        let (bytes, _) = write_all(Format::Csv, &schema, &[], &WriteOptions::default()).unwrap();
        assert_eq!(bytes, b"id,name\n");
        let (bytes, _) =
            write_all(Format::Parquet, &schema, &[], &WriteOptions::default()).unwrap();
        assert!(bytes.starts_with(b"PAR1"), "an empty Parquet file is valid");
    }

    #[test]
    fn named_time_zones_are_written_as_text() {
        let ts = arrow::array::TimestampMicrosecondArray::from(vec![0]).with_timezone("UTC");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "t",
            ts.data_type().clone(),
            false,
        )]));
        let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(ts)]).unwrap();
        for format in [Format::Csv, Format::Json] {
            let (bytes, _) = write_all(
                format,
                &schema,
                std::slice::from_ref(&b),
                &WriteOptions::default(),
            )
            .unwrap();
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.contains("1970-01-01T00:00:00"), "{format:?}: {text}");
        }
    }
}
