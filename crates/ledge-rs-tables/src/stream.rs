//! Streaming reads of one tabular file at a commit (#300, `read_table`).
//!
//! - **Parquet** is read with ranged requests (`Repo::get_range`): the footer
//!   first, then only the row groups' column chunks that were asked for.
//! - **CSV, TSV and JSON lines** are decoded as the bytes arrive
//!   (`Repo::read_stream`). Their schema is inferred from the first
//!   10,000 rows, as [`read`](crate::read) does.
//!
//! Memory stays bounded by a batch ([`BATCH_ROWS`] rows) and, for Parquet,
//! one column chunk, whatever the file's size.

use std::ops::Range;
use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::datatypes::SchemaRef;
use arrow::error::ArrowError;
use bytes::{Buf, Bytes, BytesMut};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt, TryStreamExt};
use ledge_rs_core::{ByteRange, ByteStream, Repo};
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::ArrowReaderOptions;
use parquet::arrow::async_reader::{AsyncFileReader, ParquetRecordBatchStreamBuilder};
use parquet::errors::ParquetError;
use parquet::file::metadata::{ParquetMetaData, ParquetMetaDataReader};

use crate::{Error, Format, INFER_ROWS, Result};

/// Rows per record batch.
pub const BATCH_ROWS: usize = 8192;

/// Most bytes read ahead to infer a CSV or JSON schema.
const INFER_MAX_BYTES: usize = 16 * 1024 * 1024;

/// A table being read: its schema, and its record batches as they arrive.
pub struct TableStream {
    /// The columns read, in the order asked for.
    pub schema: SchemaRef,
    /// The rows.
    pub batches: BoxStream<'static, std::result::Result<RecordBatch, ArrowError>>,
}

impl std::fmt::Debug for TableStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TableStream")
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

/// Open `path` at `reference` as a table, in `format`. `reference` should
/// be a commit id, so that every request of a ranged read sees the same
/// version. With `columns`, only those columns, in that order (for Parquet,
/// only their bytes are fetched).
pub async fn open(
    repo: Arc<dyn Repo>,
    reference: &str,
    path: &str,
    format: Format,
    columns: Option<&[String]>,
) -> Result<TableStream> {
    open_with_limit(repo, reference, path, format, columns, None).await
}

/// Like [`open`], stopping after at most `limit` rows when given.
///
/// With `limit = Some(0)`, only the schema is resolved (for Parquet, only the
/// footer is read, with no row-group column chunks fetched).
pub async fn open_with_limit(
    repo: Arc<dyn Repo>,
    reference: &str,
    path: &str,
    format: Format,
    columns: Option<&[String]>,
    limit: Option<usize>,
) -> Result<TableStream> {
    match format {
        Format::Parquet => open_parquet(repo, reference, path, columns, limit).await,
        Format::Csv | Format::Tsv | Format::Json => {
            open_text(repo, reference, path, format, columns, limit).await
        }
    }
}

fn not_found(reference: &str, path: &str) -> Error {
    Error::Core(ledge_rs_core::Error::NotFound(format!(
        "{reference}:{path}"
    )))
}

/// Positions of `columns` among `names`, in the order asked for.
fn positions(path: &str, names: &[String], columns: &[String]) -> Result<Vec<usize>> {
    columns
        .iter()
        .map(|c| {
            names
                .iter()
                .position(|n| n == c)
                .ok_or_else(|| Error::NoSuchColumn {
                    path: path.into(),
                    column: c.clone(),
                    available: names.to_vec(),
                })
        })
        .collect()
}

fn names(schema: &SchemaRef) -> Vec<String> {
    schema.fields().iter().map(|f| f.name().clone()).collect()
}

// ---- Parquet ------------------------------------------------------------------

/// A Parquet file in a repository, read by ranges.
struct RepoFile {
    repo: Arc<dyn Repo>,
    reference: String,
    path: String,
    size: u64,
}

fn external(e: impl std::error::Error + Send + Sync + 'static) -> ParquetError {
    ParquetError::External(Box::new(e))
}

impl AsyncFileReader for RepoFile {
    fn get_bytes(&mut self, range: Range<u64>) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
        async move {
            if range.is_empty() {
                return Ok(Bytes::new());
            }
            let r = ByteRange::Bounded {
                start: range.start,
                end: range.end,
            };
            self.repo
                .get_range(&self.reference, &self.path, r)
                .await
                .map_err(external)?
                .ok_or_else(|| {
                    ParquetError::General(format!("{}:{} vanished", self.reference, self.path))
                })
        }
        .boxed()
    }

    fn get_metadata<'a>(
        &'a mut self,
        _options: Option<&'a ArrowReaderOptions>,
    ) -> BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
        async move {
            let size = self.size;
            // One request usually gets the whole footer.
            let m = ParquetMetaDataReader::new()
                .with_prefetch_hint(Some(64 * 1024))
                .load_and_finish(self, size)
                .await?;
            Ok(Arc::new(m))
        }
        .boxed()
    }
}

async fn open_parquet(
    repo: Arc<dyn Repo>,
    reference: &str,
    path: &str,
    columns: Option<&[String]>,
    limit: Option<usize>,
) -> Result<TableStream> {
    let entry = repo
        .stat(reference, path)
        .await?
        .ok_or_else(|| not_found(reference, path))?;
    let file = RepoFile {
        repo,
        reference: reference.into(),
        path: path.into(),
        size: entry.size,
    };
    let read = |e: ParquetError| Error::Read {
        path: path.into(),
        reason: e.to_string(),
    };
    let mut b = ParquetRecordBatchStreamBuilder::new(file)
        .await
        .map_err(read)?
        .with_batch_size(BATCH_ROWS);
    let full = b.schema().clone();
    let (schema, order) = match columns {
        None => (full, None),
        Some(cols) => {
            let want = positions(path, &names(&full), cols)?;
            // Parquet yields the chosen columns in file order; put them
            // back in the order asked for.
            let mut sorted = want.clone();
            sorted.sort_unstable();
            sorted.dedup();
            let order: Vec<usize> = want
                .iter()
                .map(|w| sorted.binary_search(w).expect("chosen"))
                .collect();
            let mask = ProjectionMask::roots(b.parquet_schema(), sorted);
            b = b.with_projection(mask);
            (Arc::new(full.project(&want)?), Some(order))
        }
    };
    if limit == Some(0) {
        return Ok(TableStream {
            schema,
            batches: futures::stream::empty().boxed(),
        });
    }
    if let Some(n) = limit {
        b = b.with_limit(n);
    }
    let batches = b
        .build()
        .map_err(read)?
        .map_err(|e| ArrowError::ExternalError(Box::new(e)))
        .and_then(move |batch| {
            let out = match &order {
                Some(o) => batch.project(o),
                None => Ok(batch),
            };
            futures::future::ready(out)
        })
        .boxed();
    Ok(TableStream { schema, batches })
}

// ---- CSV, TSV, JSON lines --------------------------------------------------------

enum Decoder {
    Csv(Box<arrow::csv::reader::Decoder>),
    /// JSON has no projection in its decoder, so batches are projected after.
    Json(arrow::json::reader::Decoder, Option<Vec<usize>>),
}

impl Decoder {
    fn decode(&mut self, buf: &[u8]) -> std::result::Result<usize, ArrowError> {
        match self {
            Self::Csv(d) => d.decode(buf),
            Self::Json(d, _) => d.decode(buf),
        }
    }
    fn flush(&mut self) -> std::result::Result<Option<RecordBatch>, ArrowError> {
        match self {
            Self::Csv(d) => d.flush(),
            Self::Json(d, None) => d.flush(),
            Self::Json(d, Some(p)) => d.flush()?.map(|b| b.project(p)).transpose(),
        }
    }
}

struct TextState {
    input: ByteStream,
    buf: Bytes,
    eof: bool,
    dec: Decoder,
    remaining: Option<usize>,
}

/// Read ahead enough rows to infer the schema, like `read` does. Returns
/// what was read, the part of it to infer from (whole lines only: a cut-off
/// last line would look malformed), and whether that was everything.
async fn read_ahead(input: &mut ByteStream) -> Result<(Bytes, Bytes, bool)> {
    let mut prefix = BytesMut::new();
    let mut lines = 0;
    let mut eof = false;
    while lines <= INFER_ROWS && prefix.len() < INFER_MAX_BYTES {
        let Some(chunk) = input.next().await else {
            eof = true;
            break;
        };
        let chunk = chunk?;
        #[allow(clippy::naive_bytecount)] // a rough count, once per chunk
        let n = chunk.iter().filter(|&&b| b == b'\n').count();
        lines += n;
        prefix.extend_from_slice(&chunk);
    }
    let prefix = prefix.freeze();
    let sample = if eof {
        prefix.clone()
    } else {
        let end = prefix
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        prefix.slice(..end)
    };
    Ok((prefix, sample, eof))
}

/// Trim `batch` to fit within `*remaining`, updating `*remaining`.
fn cap_batch(b: RecordBatch, remaining: Option<&mut usize>) -> RecordBatch {
    match remaining {
        Some(rem) if b.num_rows() > *rem => {
            let sliced = b.slice(0, *rem);
            *rem = 0;
            sliced
        }
        Some(rem) => {
            *rem -= b.num_rows();
            b
        }
        None => b,
    }
}

async fn open_text(
    repo: Arc<dyn Repo>,
    reference: &str,
    path: &str,
    format: Format,
    columns: Option<&[String]>,
    limit: Option<usize>,
) -> Result<TableStream> {
    let (_, mut input) = repo
        .read_stream(reference, path)
        .await?
        .ok_or_else(|| not_found(reference, path))?;
    let (prefix, sample, eof) = read_ahead(&mut input).await?;
    let bad = |e: ArrowError| Error::Read {
        path: path.into(),
        reason: e.to_string(),
    };
    let (schema, dec) = match format {
        Format::Csv | Format::Tsv => {
            let delim = if format == Format::Tsv { b'\t' } else { b',' };
            let fmt = arrow::csv::reader::Format::default()
                .with_header(true)
                .with_delimiter(delim);
            let (full, _) = fmt
                .infer_schema(std::io::Cursor::new(&sample), Some(INFER_ROWS))
                .map_err(bad)?;
            let full: SchemaRef = Arc::new(full);
            let mut b = arrow::csv::ReaderBuilder::new(full.clone())
                .with_format(fmt)
                .with_batch_size(BATCH_ROWS);
            let schema = match columns {
                Some(cols) => {
                    let p = positions(path, &names(&full), cols)?;
                    b = b.with_projection(p.clone());
                    Arc::new(full.project(&p)?)
                }
                None => full,
            };
            (schema, Decoder::Csv(Box::new(b.build_decoder())))
        }
        Format::Json => {
            let mut cur = std::io::Cursor::new(&sample);
            let (full, _) =
                arrow::json::reader::infer_json_schema_from_seekable(&mut cur, Some(INFER_ROWS))
                    .map_err(bad)?;
            let full: SchemaRef = Arc::new(full);
            let d = arrow::json::ReaderBuilder::new(full.clone())
                .with_batch_size(BATCH_ROWS)
                .build_decoder()
                .map_err(bad)?;
            match columns {
                Some(cols) => {
                    let p = positions(path, &names(&full), cols)?;
                    (Arc::new(full.project(&p)?), Decoder::Json(d, Some(p)))
                }
                None => (full, Decoder::Json(d, None)),
            }
        }
        Format::Parquet => unreachable!("Parquet is read by ranges"),
    };
    if limit == Some(0) {
        return Ok(TableStream {
            schema,
            batches: futures::stream::empty().boxed(),
        });
    }
    let state = TextState {
        input,
        buf: prefix,
        eof,
        dec,
        remaining: limit,
    };
    let batches = futures::stream::try_unfold(state, |mut st| async move {
        if st.remaining == Some(0) {
            return Ok(None);
        }
        loop {
            // Decode until the decoder stops taking bytes: its batch is full,
            // or the input ended (`decode(&[])` at the end finishes the last
            // record, even without a final newline).
            loop {
                if st.buf.is_empty() && !st.eof {
                    match st.input.next().await {
                        Some(chunk) => {
                            st.buf = chunk.map_err(|e| ArrowError::ExternalError(e.into()))?;
                        }
                        None => st.eof = true,
                    }
                }
                let n = st.dec.decode(&st.buf)?;
                st.buf.advance(n);
                if n == 0 {
                    break;
                }
            }
            match st.dec.flush()? {
                Some(b) if b.num_rows() > 0 => {
                    return Ok(Some((cap_batch(b, st.remaining.as_mut()), st)));
                }
                _ if st.eof && st.buf.is_empty() => return Ok(None),
                _ => {} // e.g. an empty chunk: keep reading
            }
        }
    })
    .boxed();
    Ok(TableStream { schema, batches })
}
