//! SQL Studio: the tables at a ref with their columns, and read-only queries
//! over them (`DataFusion`, feature `sql`).

#[cfg(feature = "sql")]
use super::SQL_SLOTS;
use super::layout::{Nav, Page};
use super::versions::{file_versions, last_change_html};
use super::widgets::{query_box, result_panel};
use super::{
    Arc, Deserialize, Entry, HashMap, Html, LAST_CHANGE_DEPTH, Path, Query, RESULT_ROWS, Repo,
};
use super::{St, State, Table, Ui, UiResult, Who, enc, html, size, src};
use crate::sql;

/// Maximum tabular files listed in the `/sql` catalog table before truncating.
pub(super) const MAX_SQL_TABLES: usize = 500;
/// Maximum total files and directories visited while building the `/sql` catalog.
pub(super) const MAX_SQL_SCANNED: usize = 2_000;

/// Bounded tree walk via `list_dir` so opening `/sql` on a million-file lake
/// scans at most [`MAX_SQL_SCANNED`] items instead of every leaf in the tree.
pub(super) async fn discover_tables(
    repo: &dyn Repo,
    reference: &str,
    max_tables: usize,
    max_scanned: usize,
) -> ledge_rs_core::Result<(Vec<(String, String, Entry)>, bool)> {
    let mut stack = vec![String::new()];
    let mut tables = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;

    'walk: while let Some(prefix) = stack.pop() {
        let mut after: Option<String> = None;
        let mut subdirs = Vec::new();
        loop {
            let page_limit = (max_scanned.saturating_sub(scanned)).clamp(1, 256);
            let page = repo
                .list_dir(reference, &prefix, after.as_deref(), page_limit)
                .await?;
            for (path, entry) in page.entries {
                scanned += 1;
                if sql::format_of(&path).is_some() {
                    tables.push((sql::table_name(&path), path, entry));
                    if tables.len() >= max_tables {
                        if page.next.is_some() || !page.prefixes.is_empty() || !stack.is_empty() {
                            truncated = true;
                        }
                        break 'walk;
                    }
                }
                if scanned >= max_scanned {
                    truncated = true;
                    break 'walk;
                }
            }
            for dir in page.prefixes {
                scanned += 1;
                subdirs.push(dir);
                if scanned >= max_scanned {
                    truncated = true;
                    break 'walk;
                }
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        // Push in reverse so lexicographically earlier directories pop first.
        for dir in subdirs.into_iter().rev() {
            stack.push(dir);
        }
    }

    tables.sort_by(|a, b| a.1.cmp(&b.1));
    Ok((tables, truncated))
}

#[derive(Deserialize)]
pub(crate) struct SqlQuery {
    #[serde(rename = "ref")]
    pub(super) reference: Option<String>,
    #[serde(default)]
    pub(super) q: String,
}

/// SQL Studio: free-form read-only queries over every tabular file at a ref.
/// The tables, with their columns, are listed on the left (design 0003).
pub(crate) async fn sql(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<SqlQuery>,
) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let (tables, catalog_truncated) =
        discover_tables(r.as_ref(), &reference, MAX_SQL_TABLES, MAX_SQL_SCANNED).await?;
    let mut name_counts: HashMap<&str, usize> = HashMap::new();
    for (t, ..) in &tables {
        *name_counts.entry(t.as_str()).or_default() += 1;
    }
    let starter = |t: &str, p: &str| {
        if name_counts.get(t).copied().unwrap_or(0) > 1 {
            sql::exact_path_query(p)
        } else {
            format!("SELECT * FROM {t} LIMIT 20")
        }
    };
    let query = if q.q.trim().is_empty() {
        tables
            .first()
            .map_or_else(String::new, |(t, p, _)| starter(t, p))
    } else {
        q.q.clone()
    };
    let (result, queried_paths) =
        run_sql(r.clone(), &reference, &tables, catalog_truncated, &query).await;
    let columns = all_columns(r.as_ref(), &reference, &tables).await;
    let branches = r.branches().await?;
    let tags: Vec<String> = r.tags().await?.into_iter().map(|(t, _)| t).collect();
    let mut changes = Vec::new();
    for p in &queried_paths {
        let v = file_versions(r.as_ref(), &reference, p, LAST_CHANGE_DEPTH).await?;
        changes.push((p, v.last()));
    }
    let collisions = name_counts.values().filter(|&&c| c > 1).count();
    let catalog = Catalog {
        ui: &ui,
        name: &name,
        reference: &reference,
        tables: &tables,
        name_counts: &name_counts,
        columns: &columns,
        open: &queried_paths,
    };
    let hint = html! {
        label for="ref" { "at" }
        input.ref id="ref" name="ref" list="refs" value=(reference) title="branch, tag, commit id or expression such as main~3";
        datalist id="refs" { @for b in branches.iter().chain(&tags) { option value=(b) {} } }
        "read-only · " (RESULT_ROWS) " rows max"
    };
    let body = html! {
        div.split {
            aside.side.panel {
                div.head {
                    span.title { "Tables" } span { (tables.len()) @if catalog_truncated { "+" } }
                }
                (catalog.nav())
                @if collisions > 0 {
                    div.note { "Some paths share a table name; those are listed by path. Quote the path in SQL, e.g. " code { "\"dir/file.csv\"" } "." }
                }
                @if catalog_truncated {
                    div.note { "Showing the first " (tables.len()) " tables found. Quote any file's path to query it, e.g. " code { "\"path/to/file.parquet\"" } "." }
                }
                @if tables.len() > SCHEMA_TABLES {
                    div.note { "Columns are shown for the first " (SCHEMA_TABLES) " tables." }
                }
            }
            div {
                div.headline {
                    h1 { "SQL Studio" }
                    span.meta { "read-only queries over the CSV, TSV, Parquet and JSON-lines files at " b.mono { (reference) } }
                }
                (query_box(&ui.repo_url(&name, "/sql"), &[], &query, &hint))
                (result_panel(result.as_ref()))
                @if !changes.is_empty() {
                    div.panel {
                        div.head { span.title { "Files in this query" } }
                        table.grid { tbody { @for (p, l) in &changes {
                            tr {
                                td.mono { a href=(ui.blob_url(&name, &reference, p)) { (p) } }
                                td.x { (last_change_html(&ui, &name, l)) }
                                td { a.btn href=(ui.history_url(&name, &reference, p, None)) { "History" } }
                            }
                        } } }
                    }
                }
            }
        }
    };
    Ok(
        Page::new(&ui, &who, Nav::Sql, format!("{name}: SQL Studio"))
            .in_repo(&name, Some(&reference))
            .with_refs(&branches, &tags)
            .here(format!("/sql?q={}", enc(&q.q)))
            .render(&body)
            .await,
    )
}

/// Columns are shown for at most this many tables in SQL Studio; each
/// costs one or two ranged reads.
const SCHEMA_TABLES: usize = 100;
/// Bytes read from the start of a CSV or JSON file (or the end of a Parquet
/// file) to find its columns.
#[cfg(feature = "sql")]
const PEEK_BYTES: u64 = 64 * 1024;
/// The largest Parquet footer read for its columns.
#[cfg(feature = "sql")]
const MAX_FOOTER: u64 = 4 * 1024 * 1024;

/// The columns of one tabular file, from its first (CSV, JSON) or last
/// (Parquet) bytes. `None` if they can't be read: the list is a convenience,
/// and the query itself reports real errors.
#[cfg(feature = "sql")]
async fn table_columns(
    repo: &dyn Repo,
    reference: &str,
    path: &str,
    size: u64,
) -> Option<Vec<(String, String)>> {
    use ledge_rs_core::ByteRange;
    let format = sql::format_of(path)?;
    if size == 0 {
        return None;
    }
    let range = match format {
        ledge_rs_tables::Format::Parquet => ByteRange::Suffix(PEEK_BYTES),
        _ => ByteRange::Bounded {
            start: 0,
            end: PEEK_BYTES.min(size),
        },
    };
    let bytes = repo.get_range(reference, path, range).await.ok()??;
    match sql::peek_columns(format, &bytes, size).ok()? {
        sql::Peek::Columns(c) => Some(c),
        sql::Peek::NeedTail(n) if n <= MAX_FOOTER => {
            let bytes = repo
                .get_range(reference, path, ByteRange::Suffix(n))
                .await
                .ok()??;
            match sql::peek_columns(format, &bytes, size).ok()? {
                sql::Peek::Columns(c) => Some(c),
                sql::Peek::NeedTail(_) => None,
            }
        }
        sql::Peek::NeedTail(_) => None,
    }
}

/// The columns of the first [`SCHEMA_TABLES`] tables, eight at a time.
#[cfg_attr(not(feature = "sql"), allow(clippy::unused_async))]
async fn all_columns(
    repo: &dyn Repo,
    reference: &str,
    tables: &[(String, String, Entry)],
) -> HashMap<String, Vec<(String, String)>> {
    #[cfg(feature = "sql")]
    {
        let mut out = HashMap::new();
        let first: Vec<_> = tables.iter().take(SCHEMA_TABLES).collect();
        for chunk in first.chunks(8) {
            let got = futures::future::join_all(
                chunk
                    .iter()
                    .map(|(_, p, e)| table_columns(repo, reference, p, e.size)),
            )
            .await;
            for ((_, p, _), cols) in chunk.iter().zip(got) {
                if let Some(cols) = cols {
                    out.insert(p.clone(), cols);
                }
            }
        }
        out
    }
    #[cfg(not(feature = "sql"))]
    {
        let _ = (repo, reference, tables);
        HashMap::new()
    }
}

/// SQL Studio's table list: one `<details>` per table with its columns, the
/// file it reads, and a starter query.
struct Catalog<'a> {
    ui: &'a Ui,
    name: &'a str,
    reference: &'a str,
    tables: &'a [(String, String, Entry)],
    name_counts: &'a HashMap<&'a str, usize>,
    columns: &'a HashMap<String, Vec<(String, String)>>,
    /// Paths the current query reads: their entries start open.
    open: &'a [String],
}

impl Catalog<'_> {
    fn nav(&self) -> Html {
        let (ui, name, r) = (self.ui, self.name, self.reference);
        html! {
            @if self.tables.is_empty() {
                div.empty { "No CSV, TSV, Parquet or JSON-lines files at this ref." }
            }
            nav.tree.catalog aria-label="Tables" {
                @for (t, p, e) in self.tables {
                    @let collided = self.name_counts.get(t.as_str()).copied().unwrap_or(0) > 1;
                    @let label = if collided { sql::quoted_ident(p) } else { t.clone() };
                    @let starter = if collided { sql::exact_path_query(p) } else { format!("SELECT * FROM {t} LIMIT 20") };
                    details open[self.open.contains(p)] {
                        summary.item title=(p) {
                            span.ic { "⊞" } span.mono.tname { (label) } span.stat { (size(e.size)) }
                        }
                        div.cols {
                            @match self.columns.get(p) {
                                Some(cols) => {
                                    @for (c, ty) in cols { span.col { (c) " " span.ty { (ty) } } }
                                },
                                None => span.faint { "columns not read" },
                            }
                            div.links {
                                a href=(ui.blob_url(name, r, p)) title="Open the file" { (p) }
                                " · " a href=(ui.sql_url(name, r, &starter)) { "query" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Run `query`, registering only the tables referenced in its SQL AST, and
/// return `(result, loaded_file_paths)`. `None` result if `query` is blank.
///
/// Parquet files are registered over [`ledge_rs_core::RefStore`] for ranged
/// reads (#51); CSV, TSV and JSON-lines files are loaded into memory.
#[cfg_attr(not(feature = "sql"), allow(clippy::unused_async))]
#[allow(clippy::too_many_lines)] // one resolution step per table reference
pub(super) async fn run_sql(
    repo: Arc<dyn Repo>,
    reference: &str,
    tables: &[(String, String, Entry)],
    catalog_truncated: bool,
    query: &str,
) -> (
    Option<std::result::Result<Table, sql::SqlError>>,
    Vec<String>,
) {
    if query.trim().is_empty() {
        return (None, Vec::new());
    }
    #[cfg(feature = "sql")]
    {
        let refs = match sql::referenced_tables(query) {
            Ok(r) => r,
            Err(e) => return (Some(Err(e)), Vec::new()),
        };

        // A few queries at a time: they read up to `sql::MAX_INPUT` each and
        // run on the async workers (#282).
        let _slot = SQL_SLOTS
            .acquire()
            .await
            .expect("the semaphore is never closed");
        let mut inputs = Vec::new();
        let mut loaded_paths = Vec::new();
        let mut registered = std::collections::HashSet::new();
        let mut in_memory_bytes = 0u64;
        let mut resolved_commit: Option<(ledge_rs_core::CommitId, String)> = None;

        for tr in refs {
            // 1. Quoted exact path match (works for collided names and files beyond a truncated catalog).
            let resolved: Option<(String, String, Entry)> = if tr.quoted
                && let Some((_, p, e)) = tables.iter().find(|(_, p, _)| *p == tr.name)
            {
                Some((tr.name.clone(), p.clone(), e.clone()))
            } else if tr.quoted && sql::format_of(&tr.name).is_some() {
                match repo.stat(reference, &tr.name).await {
                    Ok(Some(e)) => Some((tr.name.clone(), tr.name.clone(), e)),
                    Ok(None) => None,
                    Err(e) => {
                        return (Some(Err(sql::SqlError::Storage(e.to_string()))), Vec::new());
                    }
                }
            } else {
                None
            };

            let (reg_name, path, entry) = if let Some(hit) = resolved {
                hit
            } else {
                let matches: Vec<&(String, String, Entry)> =
                    tables.iter().filter(|(t, ..)| *t == tr.name).collect();
                match matches.as_slice() {
                    [] => {
                        if catalog_truncated {
                            return (
                                Some(Err(sql::SqlError::Input(format!(
                                    "table '{}' was not found in the first {} discovered tables; quote its exact file path instead (e.g. SELECT * FROM \"dir/file.parquet\")",
                                    tr.name,
                                    tables.len()
                                )))),
                                Vec::new(),
                            );
                        }
                        continue;
                    }
                    [(_, p, e)] => (tr.name.clone(), p.clone(), e.clone()),
                    many => {
                        let files: Vec<String> =
                            many.iter().map(|(_, p, _)| format!("'{p}'")).collect();
                        return (
                            Some(Err(sql::SqlError::Input(format!(
                                "ambiguous table name '{}': matches multiple files ({}); query the exact file path in double quotes, e.g. SELECT * FROM {}",
                                tr.name,
                                files.join(", "),
                                sql::quoted_ident(&many[0].1)
                            )))),
                            Vec::new(),
                        );
                    }
                }
            };

            if !registered.insert(reg_name.clone()) {
                continue;
            }
            let Some(fmt) = sql::format_of(&path) else {
                continue;
            };
            if fmt == sql::Format::Parquet && sql::can_stream_parquet(&path) {
                let (_, commit_str) = if let Some(c) = &resolved_commit {
                    c
                } else {
                    let id = match repo.resolve(reference).await {
                        Ok(id) => id,
                        Err(e) => {
                            return (Some(Err(sql::SqlError::Storage(e.to_string()))), Vec::new());
                        }
                    };
                    let s = id.to_string();
                    resolved_commit.insert((id, s))
                };
                // Pin committed Parquet files to the resolved commit for
                // snapshot-isolated multi-range reads; fall back to live
                // following only for files staged/modified on a branch.
                let uncommitted = if reference == commit_str.as_str() {
                    false
                } else {
                    match repo.stat(commit_str, &path).await {
                        Ok(Some(committed)) => !committed.same_as(&entry),
                        Ok(None) => true,
                        Err(e) => {
                            return (Some(Err(sql::SqlError::Storage(e.to_string()))), Vec::new());
                        }
                    }
                };
                loaded_paths.push(path.clone());
                inputs.push(sql::TableInput::Parquet {
                    name: reg_name,
                    path,
                    size: entry.size,
                    uncommitted,
                });
                continue;
            }

            in_memory_bytes = in_memory_bytes.saturating_add(entry.size);
            if in_memory_bytes > sql::MAX_INPUT {
                return (
                    Some(Err(sql::SqlError::Input(format!(
                        "the tables in this query are over {} in total, the most the UI reads \
                         for one query; query larger files from Python (ledgers, or ledge:// \
                         paths with DuckDB or Polars)",
                        size(sql::MAX_INPUT)
                    )))),
                    Vec::new(),
                );
            }
            let bytes = match repo.get(reference, &path).await {
                Ok(Some(b)) => b,
                Ok(None) => continue,
                Err(e) => return (Some(Err(sql::SqlError::Storage(e.to_string()))), Vec::new()),
            };
            loaded_paths.push(path);
            inputs.push(sql::TableInput::Memory {
                name: reg_name,
                format: fmt,
                bytes,
            });
        }

        let parquet_ctx = resolved_commit.map(|(commit, _)| sql::ParquetContext {
            repo,
            reference: reference.to_owned(),
            commit,
            budget: sql::MAX_INPUT.saturating_sub(in_memory_bytes),
            limit_label: size(sql::MAX_INPUT),
        });
        let result = sql::query(inputs, parquet_ctx, query, RESULT_ROWS).await;
        (Some(result), loaded_paths)
    }
    #[cfg(not(feature = "sql"))]
    {
        let _ = (repo, reference, tables, catalog_truncated);
        (
            Some(Err(sql::SqlError::Execution(
                "this build has no SQL engine (feature `sql`)".into(),
            ))),
            Vec::new(),
        )
    }
}
