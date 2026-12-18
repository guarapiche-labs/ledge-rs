//! SQL over tabular files (CSV, TSV, Parquet, JSON lines) with Apache `DataFusion`.
//!
//! Files are read from a ref into memory and registered as tables. Queries are
//! read-only: DDL, DML (including `COPY ... TO`) and other statements are
//! rejected, and memory is capped.

use bytes::Bytes;

/// File formats the SQL engine reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Csv,
    Tsv,
    Parquet,
    Json,
}

/// Format by file extension.
pub(crate) fn format_of(path: &str) -> Option<Format> {
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "csv" => Some(Format::Csv),
        "tsv" => Some(Format::Tsv),
        "parquet" | "pq" => Some(Format::Parquet),
        "json" | "jsonl" | "ndjson" => Some(Format::Json),
        _ => None,
    }
}

/// SQL table name for a path: `sales/2024/q1.parquet` -> `sales_2024_q1`.
pub(crate) fn table_name(path: &str) -> String {
    let stem = path.rsplit_once('.').map_or(path, |(s, _)| s);
    let mut name: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if name.starts_with(|c: char| c.is_ascii_digit()) || name.is_empty() {
        name.insert(0, 't');
    }
    name
}

/// The query a click on a tabular file opens.
pub(crate) fn default_query(path: &str) -> String {
    format!("SELECT * FROM {} LIMIT 20", table_name(path))
}

/// A query result rendered as strings.
#[derive(Debug, Default)]
pub(crate) struct Table {
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<Vec<Option<String>>>,
    /// More rows existed than were returned.
    pub(crate) truncated: bool,
}

/// Rows only in the old version (`removed`) and only in the new one (`added`),
/// as multisets (duplicate rows count).
#[derive(Debug, Default)]
pub(crate) struct RowDiff {
    pub(crate) removed: Table,
    pub(crate) added: Table,
}

/// Largest total input to one query.
pub(crate) const MAX_INPUT: u64 = 256 * 1024 * 1024;

#[cfg(feature = "sql")]
pub(crate) use engine::{query, row_diff};

#[cfg(feature = "sql")]
mod engine {
    use std::sync::Arc;

    use datafusion::arrow::array::RecordBatch;
    use datafusion::arrow::csv::reader::Format as CsvFormat;
    use datafusion::arrow::datatypes::SchemaRef;
    use datafusion::arrow::util::display::{ArrayFormatter, FormatOptions};
    use datafusion::datasource::MemTable;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use datafusion::sql::sqlparser::dialect::GenericDialect;

    use super::{Bytes, Format, RowDiff, Table};

    type Res<T> = Result<T, String>;

    fn err(e: impl std::fmt::Display) -> String {
        e.to_string()
    }

    fn read(format: Format, bytes: Bytes) -> Res<(SchemaRef, Vec<RecordBatch>)> {
        match format {
            Format::Csv | Format::Tsv => {
                let delim = if format == Format::Tsv { b'\t' } else { b',' };
                let fmt = CsvFormat::default().with_header(true).with_delimiter(delim);
                let (schema, _) = fmt
                    .infer_schema(std::io::Cursor::new(&bytes), Some(10_000))
                    .map_err(err)?;
                let schema = Arc::new(schema);
                let reader = datafusion::arrow::csv::ReaderBuilder::new(schema.clone())
                    .with_format(fmt)
                    .build(std::io::Cursor::new(bytes))
                    .map_err(err)?;
                let batches = reader.collect::<Result<Vec<_>, _>>().map_err(err)?;
                Ok((schema, batches))
            }
            Format::Parquet => {
                let b = ParquetRecordBatchReaderBuilder::try_new(bytes).map_err(err)?;
                let schema = b.schema().clone();
                let batches = b
                    .build()
                    .map_err(err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(err)?;
                Ok((schema, batches))
            }
            Format::Json => {
                let mut cur = std::io::Cursor::new(&bytes);
                let (schema, _) = datafusion::arrow::json::reader::infer_json_schema_from_seekable(
                    &mut cur,
                    Some(10_000),
                )
                .map_err(err)?;
                let schema = Arc::new(schema);
                let reader = datafusion::arrow::json::ReaderBuilder::new(schema.clone())
                    .build(std::io::Cursor::new(bytes))
                    .map_err(err)?;
                let batches = reader.collect::<Result<Vec<_>, _>>().map_err(err)?;
                Ok((schema, batches))
            }
        }
    }

    fn context() -> Res<SessionContext> {
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_limit(512 * 1024 * 1024, 1.0)
            .build_arc()
            .map_err(err)?;
        Ok(SessionContext::new_with_config_rt(
            SessionConfig::new().with_information_schema(true),
            runtime,
        ))
    }

    fn register(ctx: &SessionContext, name: &str, format: Format, bytes: Bytes) -> Res<()> {
        let (schema, batches) = read(format, bytes).map_err(|e| format!("{name}: {e}"))?;
        let table = MemTable::try_new(schema, vec![batches]).map_err(err)?;
        ctx.register_table(name, Arc::new(table)).map_err(err)?;
        Ok(())
    }

    fn render(batches: &[RecordBatch], schema: &SchemaRef, limit: usize) -> Res<Table> {
        let opts = FormatOptions::default();
        let mut t = Table {
            columns: schema.fields().iter().map(|f| f.name().clone()).collect(),
            ..Table::default()
        };
        'outer: for b in batches {
            let fmts = b
                .columns()
                .iter()
                .map(|c| ArrayFormatter::try_new(c.as_ref(), &opts))
                .collect::<Result<Vec<_>, _>>()
                .map_err(err)?;
            for row in 0..b.num_rows() {
                if t.rows.len() == limit {
                    t.truncated = true;
                    break 'outer;
                }
                t.rows.push(
                    b.columns()
                        .iter()
                        .zip(&fmts)
                        .map(|(c, f)| (!c.is_null(row)).then(|| f.value(row).to_string()))
                        .collect(),
                );
            }
        }
        Ok(t)
    }

    /// Reject anything that is not a single read-only query.
    fn check_read_only(sql: &str) -> Res<()> {
        use datafusion::sql::sqlparser::ast::Statement;
        let stmts = datafusion::sql::sqlparser::parser::Parser::parse_sql(&GenericDialect {}, sql)
            .map_err(err)?;
        match stmts.as_slice() {
            [Statement::Query(_) | Statement::Explain { .. }] => Ok(()),
            [] => Err("empty query".into()),
            [_] => Err("only read-only queries (SELECT, WITH, EXPLAIN) are allowed".into()),
            _ => Err("one statement at a time".into()),
        }
    }

    async fn run(ctx: &SessionContext, sql: &str, limit: usize) -> Res<Table> {
        check_read_only(sql)?;
        let opts = datafusion::execution::context::SQLOptions::new()
            .with_allow_ddl(false)
            .with_allow_dml(false)
            .with_allow_statements(false);
        let df = ctx.sql_with_options(sql, opts).await.map_err(err)?;
        let schema: SchemaRef = Arc::new(df.schema().as_arrow().clone());
        let batches = df
            .limit(0, Some(limit + 1))
            .map_err(err)?
            .collect()
            .await
            .map_err(err)?;
        render(&batches, &schema, limit)
    }

    /// Run `sql` over `tables` (name, format, bytes); at most `limit` rows.
    pub(crate) async fn query(
        tables: Vec<(String, Format, Bytes)>,
        sql: &str,
        limit: usize,
    ) -> Res<Table> {
        let ctx = context()?;
        for (name, format, bytes) in tables {
            register(&ctx, &name, format, bytes)?;
        }
        run(&ctx, sql, limit).await
    }

    /// Row-level diff of two versions of one table.
    pub(crate) async fn row_diff(
        format: Format,
        old: Bytes,
        new: Bytes,
        limit: usize,
    ) -> Res<RowDiff> {
        let ctx = context()?;
        register(&ctx, "old_version", format, old)?;
        register(&ctx, "new_version", format, new)?;
        // EXCEPT is a set operation; numbering duplicates makes it a multiset one.
        let cols = ctx
            .table("old_version")
            .await
            .map_err(err)?
            .schema()
            .fields()
            .iter()
            .map(|f| format!("\"{}\"", f.name().replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");
        let numbered = |t: &str| {
            format!("SELECT *, row_number() OVER (PARTITION BY {cols}) AS \"__ledge_n\" FROM {t}")
        };
        let only_in = |a: &str, b: &str| {
            format!(
                "SELECT {cols} FROM ({} EXCEPT {}) ORDER BY {cols}",
                numbered(a),
                numbered(b)
            )
        };
        let removed = run(&ctx, &only_in("old_version", "new_version"), limit)
            .await
            .map_err(|e| format!("cannot compare rows (did the schema change?): {e}"))?;
        let added = run(&ctx, &only_in("new_version", "old_version"), limit).await?;
        Ok(RowDiff { removed, added })
    }
}

#[cfg(all(test, feature = "sql"))]
mod tests {
    use super::*;

    fn csv(s: &str) -> (String, Format, Bytes) {
        ("t".into(), Format::Csv, Bytes::from(s.to_owned()))
    }

    #[tokio::test]
    async fn queries_csv() {
        let t = query(
            vec![csv("id,name\n1,a\n2,b\n3,c\n")],
            "SELECT name FROM t WHERE id > 1 ORDER BY id",
            10,
        )
        .await
        .unwrap();
        assert_eq!(t.columns, ["name"]);
        assert_eq!(t.rows, [[Some("b".into())], [Some("c".into())]]);
        assert!(!t.truncated);
        let t = query(vec![csv("id\n1\n2\n3\n")], "SELECT * FROM t", 2)
            .await
            .unwrap();
        assert!(t.truncated);
    }

    #[tokio::test]
    async fn rejects_writes() {
        for q in [
            "COPY t TO '/tmp/ledge-ui-test.csv'",
            "CREATE TABLE x AS SELECT 1",
            "INSERT INTO t VALUES (1)",
            "SET datafusion.execution.batch_size = 1",
            "SELECT 1; SELECT 2",
        ] {
            let e = query(vec![csv("id\n1\n")], q, 10).await.unwrap_err();
            assert!(!e.is_empty(), "{q}");
        }
        assert!(!std::path::Path::new("/tmp/ledge-ui-test.csv").exists());
    }

    #[tokio::test]
    async fn diffs_rows_as_multisets() {
        let d = row_diff(
            Format::Csv,
            Bytes::from_static(b"id,v\n1,a\n2,b\n2,b\n"),
            Bytes::from_static(b"id,v\n1,a\n2,b\n3,c\n"),
            100,
        )
        .await
        .unwrap();
        assert_eq!(d.removed.rows, [[Some("2".into()), Some("b".into())]]);
        assert_eq!(d.added.rows, [[Some("3".into()), Some("c".into())]]);
    }

    #[test]
    fn names_tables() {
        assert_eq!(table_name("sales/2024/Q1.parquet"), "sales_2024_q1");
        assert_eq!(table_name("2024.csv"), "t2024");
        assert_eq!(format_of("a/b.CSV"), Some(Format::Csv));
        assert_eq!(format_of("a/b.txt"), None);
    }
}
