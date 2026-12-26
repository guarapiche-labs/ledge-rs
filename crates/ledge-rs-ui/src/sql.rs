//! SQL over tabular files (CSV, TSV, Parquet, JSON lines) with Apache `DataFusion`.
//!
//! CSV, TSV and JSON-lines files are read into memory as `MemTable`s; Parquet
//! files are registered as `ListingTable`s over [`ledge_rs_core::RefStore`] so
//! `DataFusion` reads only the footer and needed row groups / column chunks
//! (#51). Queries are read-only: DDL, DML (including `COPY ... TO`) and other
//! statements are rejected, referenced tables are extracted from the parsed SQL
//! AST, and both memory and total bytes read per query are capped.

#[cfg(feature = "sql")]
mod parquet;

#[cfg(feature = "sql")]
use bytes::Bytes;
#[cfg(feature = "sql")]
pub(crate) use ledge_rs_tables::Format;
pub(crate) use ledge_rs_tables::format_of;
#[cfg(feature = "sql")]
pub(crate) use parquet::{ParquetContext, can_stream_path as can_stream_parquet};

/// The most the UI reads into memory for one request: the tables of a query
/// together, or both versions of a table being diffed (Gian, 2026-12-23,
/// #282). The UI is for quick checks, not a warehouse, and Parquet decodes to
/// several times its size. The CLI and Python keep the larger
/// [`ledge_rs_tables::MAX_INPUT`], since they use the caller's own memory.
pub(crate) const MAX_INPUT: u64 = 32 * 1024 * 1024;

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

/// Double-quoted SQL identifier for querying an exact path (`"a/b.parquet"`).
pub(crate) fn quoted_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The query a click on a tabular file opens.
pub(crate) fn default_query(path: &str) -> String {
    format!("SELECT * FROM {} LIMIT 20", table_name(path))
}

/// Query for a specific file when its sanitized table name collides with another path.
pub(crate) fn exact_path_query(path: &str) -> String {
    format!("SELECT * FROM {} LIMIT 20", quoted_ident(path))
}

/// A query result rendered as strings.
#[derive(Debug, Default)]
pub(crate) struct Table {
    pub(crate) columns: Vec<String>,
    /// Short type name per column (`i64`, `str`, `date`, …), for headers.
    pub(crate) types: Vec<String>,
    pub(crate) rows: Vec<Vec<Option<String>>>,
    /// More rows existed than were returned.
    pub(crate) truncated: bool,
}

impl Table {
    /// Whether column `i` holds numbers (right-aligned in the UI).
    pub(crate) fn numeric(&self, i: usize) -> bool {
        self.types.get(i).is_some_and(|t| {
            t == "decimal"
                || (t.len() > 1
                    && t.starts_with(['i', 'u', 'f'])
                    && t[1..].bytes().all(|b| b.is_ascii_digit()))
        })
    }
}

/// Why a query didn't produce a result (#194). Each kind gets its own label
/// and hint in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "sql"), allow(dead_code))] // only the engine builds most kinds
pub(crate) enum SqlError {
    /// The query is wrong: it doesn't parse, isn't one read-only statement,
    /// or names a column or function that doesn't exist.
    Invalid(String),
    /// The tables the query needs can't be loaded: none or several files
    /// match a name, or they're over the UI's size limit ([`MAX_INPUT`]).
    Input(String),
    /// A file can't be read as its format (CSV, Parquet, ...).
    Read(String),
    /// The query needs more memory than its pool allows.
    Memory(String),
    /// Anything else the engine reported while running the query.
    Execution(String),
    /// Reading a table from storage failed.
    Storage(String),
}

impl SqlError {
    /// A short label for the kind of error.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "Invalid query",
            Self::Input(_) => "Can't load the tables",
            Self::Read(_) => "Can't read a table",
            Self::Memory(_) => "Out of memory",
            Self::Execution(_) => "Query failed",
            Self::Storage(_) => "Storage error",
        }
    }

    /// What to try next, if there is a general hint.
    pub(crate) fn hint(&self) -> Option<&'static str> {
        match self {
            Self::Memory(_) => Some(
                "Select fewer columns, filter rows earlier, or aggregate before joining. \
                 Larger work belongs in Python (ledgers, or ledge:// with DuckDB or Polars).",
            ),
            _ => None,
        }
    }

    /// The message itself.
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Invalid(m)
            | Self::Input(m)
            | Self::Read(m)
            | Self::Memory(m)
            | Self::Execution(m)
            | Self::Storage(m) => m,
        }
    }
}

impl std::fmt::Display for SqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.label(), self.message())
    }
}

/// What the first (or, for Parquet, last) bytes of a file say about its columns.
#[cfg(feature = "sql")]
#[derive(Debug)]
pub(crate) enum Peek {
    /// Column names and short types.
    Columns(Vec<(String, String)>),
    /// A Parquet footer needs the last this many bytes.
    NeedTail(u64),
}

/// One table to register for a query.
#[cfg(feature = "sql")]
pub(crate) enum TableInput {
    /// Bytes already loaded in memory (CSV, TSV, JSON lines, or test fixtures).
    Memory {
        name: String,
        format: Format,
        bytes: Bytes,
    },
    /// A Parquet file read on demand with ranged reads through [`ledge_rs_core::RefStore`].
    Parquet {
        name: String,
        path: String,
        size: u64,
        /// `true` when staged/modified on a branch (uses `RefStore::following`);
        /// `false` when matching the resolved commit (uses pinned `RefStore::at_commit`).
        uncommitted: bool,
    },
}

#[cfg(feature = "sql")]
pub(crate) use engine::{peek_columns, query, referenced_tables};

#[cfg(feature = "sql")]
mod engine {
    use std::collections::HashSet;
    use std::ops::ControlFlow;
    use std::sync::Arc;

    use datafusion::arrow::array::RecordBatch;
    use datafusion::arrow::datatypes::{DataType, SchemaRef};
    use datafusion::arrow::util::display::{ArrayFormatter, FormatOptions};
    use datafusion::common::TableReference;
    use datafusion::datasource::MemTable;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use datafusion::sql::sqlparser::ast::{
        Ident, ObjectName, ObjectNamePart, Query, SetExpr, Statement, TableFactor, TableWithJoins,
        Visit, Visitor,
    };
    use datafusion::sql::sqlparser::dialect::GenericDialect;
    use datafusion::sql::sqlparser::parser::Parser;

    use bytes::Bytes;

    use datafusion::error::DataFusionError;

    use super::parquet::{self, METADATA_SIZE_HINT, ParquetContext, ReadBudget};
    use super::{Format, Peek, SqlError, Table, TableInput};

    type Res<T> = Result<T, SqlError>;

    /// A table identifier extracted from the SQL AST.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub(crate) struct TableRef {
        /// Normalized identifier (`DataFusion` lowercases unquoted identifiers
        /// and preserves exact characters for quoted identifiers).
        pub(crate) name: String,
        /// Whether the identifier was quoted in SQL (e.g. `"sales/2024/Q1.parquet"`).
        pub(crate) quoted: bool,
    }

    /// An engine failure that isn't about the query's text.
    fn err(e: impl std::fmt::Display) -> SqlError {
        SqlError::Execution(e.to_string())
    }

    /// A file that can't be read as its format.
    fn read_err(e: impl std::fmt::Display) -> SqlError {
        SqlError::Read(e.to_string())
    }

    /// Classify a `DataFusion` error by its root cause (errors arrive wrapped
    /// in context): the query's own mistakes, the memory pool, storage I/O,
    /// malformed files, or the rest.
    pub(super) fn df_err(e: &DataFusionError) -> SqlError {
        let msg = e.to_string();
        match e.find_root() {
            DataFusionError::SQL(..)
            | DataFusionError::Plan(_)
            | DataFusionError::SchemaError(..)
            | DataFusionError::NotImplemented(_) => SqlError::Invalid(msg),
            DataFusionError::ResourcesExhausted(_) => SqlError::Memory(msg),
            DataFusionError::ObjectStore(_) => SqlError::Storage(msg),
            DataFusionError::ParquetError(pe) => match pe.as_ref() {
                datafusion::parquet::errors::ParquetError::External(src)
                    if src.is::<datafusion::object_store::Error>() =>
                {
                    SqlError::Storage(msg)
                }
                _ => SqlError::Read(msg),
            },
            _ => SqlError::Execution(msg),
        }
    }

    fn norm_ident(ident: &Ident) -> (String, bool) {
        if ident.quote_style.is_some() {
            (ident.value.clone(), true)
        } else {
            (ident.value.to_ascii_lowercase(), false)
        }
    }

    fn ident_of_part(part: &ObjectNamePart) -> Option<&Ident> {
        part.as_ident()
    }

    fn extract_object_name(name: &ObjectName) -> Option<TableRef> {
        match name.0.as_slice() {
            [only] => {
                let (n, quoted) = norm_ident(ident_of_part(only)?);
                Some(TableRef { name: n, quoted })
            }
            [schema, table] => {
                let (s, _) = norm_ident(ident_of_part(schema)?);
                if s == "information_schema" {
                    return None;
                }
                if s == "public" {
                    let (t, quoted) = norm_ident(ident_of_part(table)?);
                    return Some(TableRef { name: t, quoted });
                }
                None
            }
            [catalog, schema, table] => {
                let (c, _) = norm_ident(ident_of_part(catalog)?);
                let (s, _) = norm_ident(ident_of_part(schema)?);
                if c == "datafusion" && s == "public" {
                    let (t, quoted) = norm_ident(ident_of_part(table)?);
                    return Some(TableRef { name: t, quoted });
                }
                None
            }
            _ => None,
        }
    }

    /// Parse `sql` and reject anything that is not a single read-only query.
    fn parse_read_only(sql: &str) -> Res<Statement> {
        let mut stmts = Parser::parse_sql(&GenericDialect {}, sql)
            .map_err(|e| SqlError::Invalid(e.to_string()))?;
        match stmts.as_slice() {
            [Statement::Query(_) | Statement::Explain { .. }] => Ok(stmts.remove(0)),
            [] => Err(SqlError::Invalid("empty query".into())),
            [_] => Err(SqlError::Invalid(
                "only read-only queries (SELECT, WITH, EXPLAIN) are allowed".into(),
            )),
            _ => Err(SqlError::Invalid("one statement at a time".into())),
        }
    }

    /// Walk `stmt` with proper lexical CTE scoping to collect physical table
    /// references in encounter order, without duplicates.
    pub(crate) fn referenced_tables(sql: &str) -> Res<Vec<TableRef>> {
        let stmt = parse_read_only(sql)?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut ctes = HashSet::new();
        match &stmt {
            Statement::Query(q) => collect_query(q, &mut ctes, &mut seen, &mut out),
            Statement::Explain { statement, .. } => {
                if let Statement::Query(q) = statement.as_ref() {
                    collect_query(q, &mut ctes, &mut seen, &mut out);
                } else {
                    return Err(SqlError::Invalid(
                        "only read-only queries (SELECT, WITH, EXPLAIN) are allowed".into(),
                    ));
                }
            }
            _ => unreachable!("checked in parse_read_only"),
        }
        Ok(out)
    }

    fn record_table(
        name: &ObjectName,
        ctes: &HashSet<String>,
        seen: &mut HashSet<TableRef>,
        out: &mut Vec<TableRef>,
    ) {
        if let Some(tr) = extract_object_name(name) {
            if name.0.len() == 1 && ctes.contains(&tr.name) {
                return;
            }
            if seen.insert(tr.clone()) {
                out.push(tr);
            }
        }
    }

    fn collect_query(
        q: &Query,
        outer_ctes: &mut HashSet<String>,
        seen: &mut HashSet<TableRef>,
        out: &mut Vec<TableRef>,
    ) {
        let mut local_ctes = outer_ctes.clone();
        if let Some(with) = &q.with {
            for cte in &with.cte_tables {
                let (alias, _) = norm_ident(&cte.alias.name);
                if with.recursive {
                    local_ctes.insert(alias.clone());
                    collect_query(&cte.query, &mut local_ctes, seen, out);
                } else {
                    collect_query(&cte.query, &mut local_ctes, seen, out);
                    local_ctes.insert(alias);
                }
            }
        }
        collect_set_expr(&q.body, &mut local_ctes, seen, out);
    }

    fn collect_set_expr(
        body: &SetExpr,
        ctes: &mut HashSet<String>,
        seen: &mut HashSet<TableRef>,
        out: &mut Vec<TableRef>,
    ) {
        match body {
            SetExpr::Select(sel) => {
                for twj in &sel.from {
                    collect_table_with_joins(twj, ctes, seen, out);
                }
                // Visit scalar/EXISTS/IN subqueries inside SELECT projections, WHERE, HAVING, etc.
                let mut sub = SubqueryVisitor { ctes, seen, out };
                for item in &sel.projection {
                    let _ = item.visit(&mut sub);
                }
                if let Some(sel_where) = &sel.selection {
                    let _ = sel_where.visit(&mut sub);
                }
                if let Some(having) = &sel.having {
                    let _ = having.visit(&mut sub);
                }
            }
            SetExpr::Query(q) => collect_query(q, ctes, seen, out),
            SetExpr::SetOperation { left, right, .. } => {
                collect_set_expr(left, ctes, seen, out);
                collect_set_expr(right, ctes, seen, out);
            }
            SetExpr::Table(t) => {
                if let Some(name) = &t.table_name {
                    let tr = TableRef {
                        name: name.to_ascii_lowercase(),
                        quoted: false,
                    };
                    if !ctes.contains(&tr.name) && seen.insert(tr.clone()) {
                        out.push(tr);
                    }
                }
            }
            _ => {}
        }
    }

    fn collect_table_with_joins(
        twj: &TableWithJoins,
        ctes: &mut HashSet<String>,
        seen: &mut HashSet<TableRef>,
        out: &mut Vec<TableRef>,
    ) {
        collect_table_factor(&twj.relation, ctes, seen, out);
        for join in &twj.joins {
            collect_table_factor(&join.relation, ctes, seen, out);
            let mut sub = SubqueryVisitor { ctes, seen, out };
            let _ = join.join_operator.visit(&mut sub);
        }
    }

    fn collect_table_factor(
        tf: &TableFactor,
        ctes: &mut HashSet<String>,
        seen: &mut HashSet<TableRef>,
        out: &mut Vec<TableRef>,
    ) {
        match tf {
            TableFactor::Table { name, .. } => record_table(name, ctes, seen, out),
            TableFactor::Derived { subquery, .. } => collect_query(subquery, ctes, seen, out),
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => collect_table_with_joins(table_with_joins, ctes, seen, out),
            _ => {
                let mut sub = SubqueryVisitor { ctes, seen, out };
                let _ = tf.visit(&mut sub);
            }
        }
    }

    /// Walks expressions (e.g. `WHERE id IN (SELECT ...)` or `EXISTS (...)`)
    /// and delegates nested `Query` nodes to `collect_query` so their CTE scopes
    /// are honored accurately.
    struct SubqueryVisitor<'a> {
        ctes: &'a mut HashSet<String>,
        seen: &'a mut HashSet<TableRef>,
        out: &'a mut Vec<TableRef>,
    }

    impl Visitor for SubqueryVisitor<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
            collect_query(query, self.ctes, self.seen, self.out);
            ControlFlow::Continue(())
        }
    }

    fn context() -> Res<SessionContext> {
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_limit(512 * 1024 * 1024, 1.0)
            .build_arc()
            .map_err(err)?;
        // Keep single-file scans unsplit so `LIMIT` previews read row groups
        // in order and stop immediately instead of fetching several in parallel.
        let mut config = SessionConfig::new()
            .with_information_schema(true)
            .with_repartition_file_scans(false);
        config.options_mut().execution.parquet.metadata_size_hint = Some(METADATA_SIZE_HINT);
        Ok(SessionContext::new_with_config_rt(config, runtime))
    }

    fn register(ctx: &SessionContext, name: &str, format: Format, bytes: Bytes) -> Res<()> {
        let t = ledge_rs_tables::read(format, bytes)
            .map_err(|e| SqlError::Read(format!("{name}: {e}")))?;
        let table = MemTable::try_new(t.schema, vec![t.batches]).map_err(err)?;
        ctx.register_table(TableReference::bare(name), Arc::new(table))
            .map_err(err)?;
        Ok(())
    }

    /// A short name for a column type, as shown in result headers.
    fn short_type(t: &DataType) -> String {
        match t {
            DataType::Int8 => "i8",
            DataType::Int16 => "i16",
            DataType::Int32 => "i32",
            DataType::Int64 => "i64",
            DataType::UInt8 => "u8",
            DataType::UInt16 => "u16",
            DataType::UInt32 => "u32",
            DataType::UInt64 => "u64",
            DataType::Float16 => "f16",
            DataType::Float32 => "f32",
            DataType::Float64 => "f64",
            DataType::Decimal128(..) | DataType::Decimal256(..) => "decimal",
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "str",
            DataType::Boolean => "bool",
            DataType::Date32 | DataType::Date64 => "date",
            DataType::Timestamp(..) => "timestamp",
            DataType::Time32(_) | DataType::Time64(_) => "time",
            DataType::Duration(_) | DataType::Interval(_) => "interval",
            DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::FixedSizeBinary(_) => "bytes",
            DataType::List(_) | DataType::LargeList(_) | DataType::FixedSizeList(..) => "list",
            DataType::Struct(_) => "struct",
            DataType::Map(..) => "map",
            DataType::Null => "null",
            DataType::Dictionary(_, v) => return short_type(v),
            other => return other.to_string().to_lowercase(),
        }
        .to_owned()
    }

    fn render(batches: &[RecordBatch], schema: &SchemaRef, limit: usize) -> Res<Table> {
        let opts = FormatOptions::default();
        let mut t = Table {
            columns: schema.fields().iter().map(|f| f.name().clone()).collect(),
            types: schema
                .fields()
                .iter()
                .map(|f| short_type(f.data_type()))
                .collect(),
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

    async fn run(
        ctx: &SessionContext,
        sql: &str,
        limit: usize,
        budget: Option<&ReadBudget>,
    ) -> Res<Table> {
        let _ = parse_read_only(sql)?;
        let map_err = |e: DataFusionError| {
            if let Some(b) = budget
                && b.is_exceeded()
            {
                return b.limit_error();
            }
            df_err(&e)
        };
        let opts = datafusion::execution::context::SQLOptions::new()
            .with_allow_ddl(false)
            .with_allow_dml(false)
            .with_allow_statements(false);
        let df = ctx.sql_with_options(sql, opts).await.map_err(map_err)?;
        let schema: SchemaRef = Arc::new(df.schema().as_arrow().clone());
        let batches = df
            .limit(0, Some(limit + 1))
            .map_err(map_err)?
            .collect()
            .await
            .map_err(map_err)?;
        render(&batches, &schema, limit)
    }

    /// The columns of a tabular file of `size` bytes, from `bytes`: its
    /// first bytes for CSV, TSV and JSON lines (types inferred from the
    /// complete rows they hold), or its last bytes for Parquet (the footer).
    pub(crate) fn peek_columns(format: Format, bytes: &Bytes, size: u64) -> Res<Peek> {
        use std::io::Cursor;

        use datafusion::parquet::arrow::parquet_to_arrow_schema;
        use datafusion::parquet::errors::ParquetError;
        use datafusion::parquet::file::metadata::ParquetMetaDataReader;

        let cols = |s: &datafusion::arrow::datatypes::Schema| {
            Peek::Columns(
                s.fields()
                    .iter()
                    .map(|f| (f.name().clone(), short_type(f.data_type())))
                    .collect(),
            )
        };
        // Only complete lines, unless this is the whole file.
        let lines = || {
            if bytes.len() as u64 >= size {
                bytes.clone()
            } else {
                let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                bytes.slice(..end)
            }
        };
        match format {
            Format::Csv | Format::Tsv => {
                let delim = if format == Format::Tsv { b'\t' } else { b',' };
                let (schema, _) = datafusion::arrow::csv::reader::Format::default()
                    .with_header(true)
                    .with_delimiter(delim)
                    .infer_schema(Cursor::new(lines()), None)
                    .map_err(read_err)?;
                Ok(cols(&schema))
            }
            Format::Json => {
                let (schema, _) = datafusion::arrow::json::reader::infer_json_schema_from_seekable(
                    &mut Cursor::new(lines()),
                    None,
                )
                .map_err(read_err)?;
                Ok(cols(&schema))
            }
            Format::Parquet => {
                let mut reader = ParquetMetaDataReader::new();
                match reader.try_parse_sized(bytes, size) {
                    Ok(()) => {
                        let meta = reader.finish().map_err(read_err)?;
                        let file = meta.file_metadata();
                        let schema =
                            parquet_to_arrow_schema(file.schema_descr(), file.key_value_metadata())
                                .map_err(read_err)?;
                        Ok(cols(&schema))
                    }
                    Err(ParquetError::NeedMoreData(n)) => Ok(Peek::NeedTail(n as u64)),
                    Err(e) => Err(read_err(e)),
                }
            }
        }
    }

    /// Run `sql` over `tables` (in-memory and/or ranged Parquet); at most `limit` rows.
    pub(crate) async fn query(
        tables: Vec<TableInput>,
        parquet_ctx: Option<ParquetContext>,
        sql: &str,
        limit: usize,
    ) -> Res<Table> {
        let ctx = context()?;
        let need_live = tables.iter().any(|t| {
            matches!(
                t,
                TableInput::Parquet {
                    uncommitted: true,
                    ..
                }
            )
        });
        let budget = match &parquet_ctx {
            Some(p) => Some(parquet::register_stores(&ctx, p, need_live)?),
            None => None,
        };
        for table in tables {
            match table {
                TableInput::Memory {
                    name,
                    format,
                    bytes,
                } => register(&ctx, &name, format, bytes)?,
                TableInput::Parquet {
                    name,
                    path,
                    size,
                    uncommitted,
                } => {
                    let b = budget.as_deref().ok_or_else(|| {
                        SqlError::Execution("missing ParquetContext for Parquet table".into())
                    })?;
                    parquet::register_table(&ctx, &name, &path, size, uncommitted, b, df_err)
                        .await?;
                }
            }
        }
        run(&ctx, sql, limit, budget.as_deref()).await
    }
}

#[cfg(all(test, feature = "sql"))]
mod tests {
    use bytes::Bytes;
    use datafusion::error::DataFusionError;

    use super::*;

    fn csv(s: &str) -> TableInput {
        TableInput::Memory {
            name: "t".into(),
            format: Format::Csv,
            bytes: Bytes::from(s.to_owned()),
        }
    }

    async fn query_mem(
        tables: Vec<TableInput>,
        sql: &str,
        limit: usize,
    ) -> Result<Table, SqlError> {
        query(tables, None, sql, limit).await
    }

    /// #194: errors say what kind of problem they are, so the UI can label
    /// them and suggest the right next step.
    #[tokio::test]
    async fn errors_are_classified() {
        let t = || vec![csv("id,name\n1,a\n")];
        let kind = |e: SqlError| match e {
            SqlError::Invalid(_) => "invalid",
            SqlError::Input(_) => "input",
            SqlError::Read(_) => "read",
            SqlError::Memory(_) => "memory",
            SqlError::Execution(_) => "execution",
            SqlError::Storage(_) => "storage",
        };
        for (q, want) in [
            ("SELEC 1", "invalid"),                      // doesn't parse
            ("SELECT nope FROM t", "invalid"),           // unknown column
            ("SELECT * FROM missing", "invalid"),        // unknown table
            ("SELECT no_such_fn(id) FROM t", "invalid"), // unknown function
            ("DELETE FROM t", "invalid"),                // not read-only
        ] {
            let e = query_mem(t(), q, 10).await.unwrap_err();
            assert_eq!(kind(e.clone()), want, "{q}: {e:?}");
        }
        // a file that isn't what its extension says
        let bad = vec![TableInput::Memory {
            name: "t".to_owned(),
            format: Format::Parquet,
            bytes: Bytes::from_static(b"not parquet"),
        }];
        let e = query_mem(bad, "SELECT * FROM t", 10).await.unwrap_err();
        assert_eq!(kind(e.clone()), "read", "{e:?}");
        // the memory pool, even when the engine wraps the error in context
        let oom = DataFusionError::ResourcesExhausted("pool".into());
        assert_eq!(kind(engine::df_err(&oom)), "memory");
        let wrapped = oom.context("while sorting");
        let e = engine::df_err(&wrapped);
        assert!(e.hint().is_some() && e.label() == "Out of memory", "{e:?}");
        // Parquet format errors classify as Read, ObjectStore errors as Storage
        let pq_err = DataFusionError::ParquetError(Box::new(
            datafusion::parquet::errors::ParquetError::General("bad footer".into()),
        ));
        assert_eq!(kind(engine::df_err(&pq_err)), "read");
        let os_err =
            DataFusionError::ObjectStore(Box::new(datafusion::object_store::Error::Generic {
                store: "RefStore",
                source: "boom".into(),
            }));
        assert_eq!(kind(engine::df_err(&os_err)), "storage");
        let pq_os_err = DataFusionError::ParquetError(Box::new(
            datafusion::parquet::errors::ParquetError::External(Box::new(
                datafusion::object_store::Error::Generic {
                    store: "RefStore",
                    source: "boom".into(),
                },
            )),
        ));
        assert_eq!(kind(engine::df_err(&pq_os_err)), "storage");
        // anything else
        let other = DataFusionError::Execution("boom".into());
        assert_eq!(kind(engine::df_err(&other)), "execution");
    }

    #[tokio::test]
    async fn queries_csv_and_quoted_path_names() {
        let t = query_mem(
            vec![csv("id,name\n1,a\n2,b\n3,c\n")],
            "SELECT name FROM t WHERE id > 1 ORDER BY id",
            10,
        )
        .await
        .unwrap();
        assert_eq!(t.columns, ["name"]);
        assert_eq!(t.rows, [[Some("b".into())], [Some("c".into())]]);
        assert!(!t.truncated);

        // Column types, for the headers; numbers are right-aligned.
        let t = query_mem(vec![csv("id,name,score\n1,a,0.5\n")], "SELECT * FROM t", 10)
            .await
            .unwrap();
        assert_eq!(t.types, ["i64", "str", "f64"]);
        assert_eq!(
            (t.numeric(0), t.numeric(1), t.numeric(2)),
            (true, false, true)
        );

        // Quoted exact file paths (containing `/` and `.`) register as bare tables.
        let t = query_mem(
            vec![TableInput::Memory {
                name: "sales/2024/Q1.csv".into(),
                format: Format::Csv,
                bytes: Bytes::from_static(b"id\n42\n"),
            }],
            r#"SELECT id FROM "sales/2024/Q1.csv""#,
            10,
        )
        .await
        .unwrap();
        assert_eq!(t.rows, [[Some("42".into())]]);
    }

    /// SQL Studio lists each table's columns from a few bytes of the file:
    /// the first complete lines of a CSV, or a Parquet file's footer.
    #[test]
    fn peeks_columns_from_the_head_or_the_footer() {
        use std::sync::Arc;

        use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::parquet::arrow::ArrowWriter;

        let csv = Bytes::from_static(b"id,name\n1,ada\n2,gra");
        let Peek::Columns(c) = peek_columns(Format::Csv, &csv, 1000).unwrap() else {
            panic!("needs no more bytes")
        };
        assert_eq!(
            c,
            [("id".into(), "i64".into()), ("name".into(), "str".into())]
        );

        let schema = Arc::new(Schema::new(vec![
            Field::new("n", DataType::Int64, false),
            Field::new("s", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec![Some("a"), None])),
            ],
        )
        .unwrap();
        let mut file = Vec::new();
        let mut w = ArrowWriter::try_new(&mut file, schema, None).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let file = Bytes::from(file);
        let size = file.len() as u64;
        // too few bytes: asks for the footer's size
        let Peek::NeedTail(n) =
            peek_columns(Format::Parquet, &file.slice(file.len() - 8..), size).unwrap()
        else {
            panic!("8 bytes hold no footer")
        };
        let tail = file.slice(file.len() - usize::try_from(n).unwrap()..);
        let Peek::Columns(c) = peek_columns(Format::Parquet, &tail, size).unwrap() else {
            panic!("the footer is enough")
        };
        assert_eq!(c, [("n".into(), "i64".into()), ("s".into(), "str".into())]);
    }

    #[test]
    fn ast_extracts_only_physical_tables_and_respects_ctes() {
        let names = |q: &str| -> Vec<(String, bool)> {
            referenced_tables(q)
                .unwrap()
                .into_iter()
                .map(|r| (r.name, r.quoted))
                .collect()
        };

        // Keywords (`SELECT`, `FROM`, `LIMIT`) and prefix substrings (`orders` vs `orders_2025`)
        // never match unrelated tables.
        assert_eq!(
            names("SELECT t, from_col FROM Orders_2025 LIMIT 20"),
            vec![("orders_2025".into(), false)]
        );

        // CTE aliases are not treated as physical tables...
        assert_eq!(
            names("WITH t AS (SELECT * FROM raw_events) SELECT * FROM t"),
            vec![("raw_events".into(), false)]
        );
        // ...unless a non-recursive CTE reads a physical table of the same name in its own body.
        assert_eq!(
            names("WITH t AS (SELECT * FROM t WHERE id > 0) SELECT * FROM t"),
            vec![("t".into(), false)]
        );

        // Joins, subqueries in WHERE, EXPLAIN, quoted paths, and information_schema.
        assert_eq!(
            names(
                r#"EXPLAIN SELECT a.id FROM bronze_a a JOIN "sales/2024_q1.parquet" b ON a.id = b.id WHERE a.id IN (SELECT id FROM public.allowlist) AND EXISTS (SELECT 1 FROM information_schema.tables)"#
            ),
            vec![
                ("bronze_a".into(), false),
                ("sales/2024_q1.parquet".into(), true),
                ("allowlist".into(), false),
            ]
        );
    }

    #[tokio::test]
    async fn rejects_writes() {
        for q in [
            "COPY t TO '/tmp/ledge-ui-test.csv'",
            "CREATE TABLE x AS SELECT 1",
            "INSERT INTO t VALUES (1)",
            "SET datafusion.execution.batch_size = 1",
            "SELECT 1; SELECT 2",
            "EXPLAIN COPY t TO '/tmp/ledge-ui-test.csv'",
        ] {
            let e = query_mem(vec![csv("id\n1\n")], q, 10).await.unwrap_err();
            assert!(matches!(e, SqlError::Invalid(_)), "{q}: {e:?}");
        }
        assert!(!std::path::Path::new("/tmp/ledge-ui-test.csv").exists());
    }

    #[test]
    fn names_tables() {
        assert_eq!(table_name("sales/2024/Q1.parquet"), "sales_2024_q1");
        assert_eq!(table_name("2024.csv"), "t2024");
        assert_eq!(format_of("a/b.CSV"), Some(Format::Csv));
        assert_eq!(format_of("a/b.txt"), None);
    }

    /// #51: a Parquet file larger than the per-query byte budget can still be
    /// previewed via ranged reads, while a query that scans past the budget is
    /// refused with `SqlError::Input`.
    #[tokio::test]
    async fn ranged_parquet_enforces_byte_budget_without_blocking_previews() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::object_store::memory::InMemory;
        use datafusion::parquet::arrow::ArrowWriter;
        use datafusion::parquet::basic::Compression;
        use datafusion::parquet::file::properties::WriterProperties;
        use ledge_rs_core::{Repo, RepoOptions, Repository, TreeConfig};

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let props = WriterProperties::builder()
            .set_compression(Compression::UNCOMPRESSED)
            .build();
        let mut buf = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buf, Arc::clone(&schema), Some(props)).unwrap();
        let mut seed = 0x1234_5678_9abc_def0u64;
        for g in 0..10usize {
            let ids: Vec<i64> = (0..100)
                .map(|r| i64::try_from(g * 100 + r).unwrap())
                .collect();
            let payloads: Vec<String> = (0..100)
                .map(|_| {
                    (0..512)
                        .map(|_| {
                            seed ^= seed << 13;
                            seed ^= seed >> 7;
                            seed ^= seed << 17;
                            (b'a' + (seed % 26) as u8) as char
                        })
                        .collect()
                })
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(ids)),
                    Arc::new(StringArray::from(payloads)),
                ],
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.flush().unwrap();
        }
        writer.close().unwrap();
        let file = Bytes::from(buf);
        let file_size = file.len() as u64;
        assert!(file_size > 500_000, "got {file_size}");

        let store: Arc<dyn datafusion::object_store::ObjectStore> = Arc::new(InMemory::new());
        let repo = Arc::new(
            Repository::create(
                store,
                "",
                "main",
                TreeConfig::default(),
                RepoOptions::default(),
            )
            .await
            .unwrap(),
        );
        repo.set_protected_branches(vec![]).await.unwrap();
        repo.put("main", "big.parquet", file).await.unwrap();
        let commit = repo.commit("main", "seed", BTreeMap::new()).await.unwrap();

        let make_ctx = || ParquetContext {
            repo: Arc::clone(&repo) as Arc<dyn Repo>,
            reference: "main".into(),
            commit,
            budget: 150 * 1024,
            limit_label: "150.0 KiB".into(),
        };
        let make_table = || {
            vec![TableInput::Parquet {
                name: "big".into(),
                path: "big.parquet".into(),
                size: file_size,
                uncommitted: false,
            }]
        };

        // Preview of a >500 KiB file succeeds under a 150 KiB read budget.
        let t = query(
            make_table(),
            Some(make_ctx()),
            "SELECT * FROM big LIMIT 20",
            100,
        )
        .await
        .unwrap();
        assert_eq!(t.rows.len(), 20);
        assert_eq!(t.rows[0][0].as_deref(), Some("0"));

        // Full scan of the wide payload column trips the 150 KiB read budget.
        let err = query(
            make_table(),
            Some(make_ctx()),
            "SELECT count(DISTINCT payload) FROM big",
            100,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SqlError::Input(_)), "{err:?}");
        assert!(err.message().contains("150.0 KiB"), "{err}");
    }
}
