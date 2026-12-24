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
    match format {
        Format::Parquet => open_parquet(repo, reference, path, columns).await,
        Format::Csv | Format::Tsv | Format::Json => {
            open_text(repo, reference, path, format, columns).await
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

async fn open_text(
    repo: Arc<dyn Repo>,
    reference: &str,
    path: &str,
    format: Format,
    columns: Option<&[String]>,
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
    let state = TextState {
        input,
        buf: prefix,
        eof,
        dec,
    };
    let batches = futures::stream::try_unfold(state, |mut st| async move {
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
                Some(b) if b.num_rows() > 0 => return Ok(Some((b, st))),
                _ if st.eof && st.buf.is_empty() => return Ok(None),
                _ => {} // e.g. an empty chunk: keep reading
            }
        }
    })
    .boxed();
    Ok(TableStream { schema, batches })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::write::{WriteOptions, write_all};
    use arrow::array::{Int64Array, StringArray};
    use arrow::compute::concat_batches;
    use arrow::datatypes::{DataType, Field, Schema};
    use ledge_rs_core::{RepoOptions, Repository, TreeConfig};
    use object_store::memory::InMemory;

    fn table(n: i64) -> (SchemaRef, RecordBatch) {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, true),
            Field::new("name", DataType::Utf8, true),
            Field::new("score", DataType::Int64, true),
        ]));
        let b = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from_iter_values(0..n)),
                Arc::new(StringArray::from_iter_values(
                    (0..n).map(|i| format!("n{i}")),
                )),
                Arc::new(Int64Array::from_iter_values((0..n).map(|i| i * 10))),
            ],
        )
        .unwrap();
        (schema, b)
    }

    async fn repo_with(path: &str, bytes: Vec<u8>) -> (Arc<dyn Repo>, String) {
        let r = Repository::create(
            Arc::new(InMemory::new()),
            "",
            "main",
            TreeConfig::default(),
            RepoOptions::default(),
        )
        .await
        .unwrap();
        r.set_protected_branches(vec![]).await.unwrap();
        r.put("main", path, Bytes::from(bytes)).await.unwrap();
        let c = r.commit("main", "t", BTreeMap::new()).await.unwrap();
        (Arc::new(r), c.to_string())
    }

    async fn collect(t: TableStream) -> RecordBatch {
        let schema = t.schema.clone();
        let batches: Vec<RecordBatch> = t.batches.try_collect().await.unwrap();
        assert!(batches.iter().all(|b| b.num_rows() <= BATCH_ROWS));
        concat_batches(&schema, &batches).unwrap()
    }

    #[tokio::test]
    async fn every_format_round_trips_in_batches() {
        let (schema, b) = table(20_000);
        for (path, format) in [
            ("t.parquet", Format::Parquet),
            ("t.csv", Format::Csv),
            ("t.tsv", Format::Tsv),
            ("t.jsonl", Format::Json),
        ] {
            let (bytes, _) = write_all(
                format,
                &schema,
                std::slice::from_ref(&b),
                &WriteOptions::default(),
            )
            .unwrap();
            let (repo, commit) = repo_with(path, bytes).await;
            let t = open(repo, &commit, path, format, None).await.unwrap();
            assert_eq!(collect(t).await, b, "{path}");
        }
    }

    #[tokio::test]
    async fn columns_are_read_in_the_order_asked_for() {
        let (schema, b) = table(100);
        let want = vec!["score".to_owned(), "id".to_owned()];
        let expected = b.project(&[2, 0]).unwrap();
        for (path, format) in [
            ("t.parquet", Format::Parquet),
            ("t.csv", Format::Csv),
            ("t.jsonl", Format::Json),
        ] {
            let (bytes, _) = write_all(
                format,
                &schema,
                std::slice::from_ref(&b),
                &WriteOptions::default(),
            )
            .unwrap();
            let (repo, commit) = repo_with(path, bytes).await;
            let t = open(repo.clone(), &commit, path, format, Some(&want))
                .await
                .unwrap();
            assert_eq!(collect(t).await, expected, "{path}");
            let err = open(repo, &commit, path, format, Some(&["nope".to_owned()]))
                .await
                .unwrap_err();
            assert!(
                matches!(err, Error::NoSuchColumn { ref column, .. } if column == "nope"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn parquet_fetches_only_the_columns_asked_for() {
        // A small column next to a large one: reading only the small one
        // must not download the large one.
        let rows = 20_000;
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("blob", DataType::Utf8, false),
        ]));
        let blob: String = "x".repeat(200);
        let b = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from_iter_values(0..rows)),
                Arc::new(StringArray::from_iter_values(
                    (0..rows).map(|i| format!("{i}{blob}")),
                )),
            ],
        )
        .unwrap();
        let opts = WriteOptions {
            compression: crate::write::Compression::None,
            ..WriteOptions::default()
        };
        let (bytes, _) =
            write_all(Format::Parquet, &schema, std::slice::from_ref(&b), &opts).unwrap();
        let size = bytes.len() as u64;
        let store = ledge_rs_core::Store::new(Arc::new(InMemory::new()), "");
        let r = Repository::create_on(
            store.clone(),
            "main",
            TreeConfig::default(),
            RepoOptions::default(),
        )
        .await
        .unwrap();
        r.set_protected_branches(vec![]).await.unwrap();
        r.put("main", "t.parquet", Bytes::from(bytes))
            .await
            .unwrap();
        let commit = r.commit("main", "t", BTreeMap::new()).await.unwrap();
        let repo: Arc<dyn Repo> = Arc::new(r);
        let before = store.stats().bytes_read;
        let table = open(
            repo,
            &commit.to_string(),
            "t.parquet",
            Format::Parquet,
            Some(&["id".to_owned()]),
        )
        .await
        .unwrap();
        assert_eq!(collect(table).await, b.project(&[0]).unwrap());
        let read = store.stats().bytes_read - before;
        assert!(
            read < size / 4,
            "read {read} of {size} bytes for a column that is a few % of the file"
        );
    }

    #[tokio::test]
    async fn a_missing_file_is_not_found() {
        let (repo, commit) = repo_with("x.csv", b"a\n1\n".to_vec()).await;
        for (path, format) in [("y.parquet", Format::Parquet), ("y.csv", Format::Csv)] {
            let err = open(repo.clone(), &commit, path, format, None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, Error::Core(ledge_rs_core::Error::NotFound(_))),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn a_last_line_without_newline_is_read() {
        let (repo, commit) = repo_with("x.csv", b"a,b\n1,x\n2,y".to_vec()).await;
        let t = open(repo, &commit, "x.csv", Format::Csv, None)
            .await
            .unwrap();
        assert_eq!(collect(t).await.num_rows(), 2);
    }
}
