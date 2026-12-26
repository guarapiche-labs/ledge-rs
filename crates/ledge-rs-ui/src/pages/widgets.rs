//! Building blocks shared by pages: the data table, query box and result panel,
//! the row-diff table, and commit rows.

use super::{Commit, CommitId, Html, ROWS, Table, Ui, ago, author, html, short};
use crate::sql;

/// A query result: row numbers, column types in the header, numbers
/// right-aligned (design 0003, layout v1).
fn data_table(t: &Table) -> Html {
    html! {
        div.scroll { table.grid.data {
            thead { tr {
                th.rn {}
                @for (i, c) in t.columns.iter().enumerate() {
                    th.num[t.numeric(i)] {
                        (c) @if let Some(ty) = t.types.get(i) { " " span.ty { (ty) } }
                    }
                }
            } }
            tbody {
                @for (n, row) in t.rows.iter().enumerate() {
                    tr {
                        td.rn { (n + 1) }
                        @for (i, v) in row.iter().enumerate() {
                            @match v {
                                Some(v) => td.num[t.numeric(i)] { (v) },
                                None => td.null { "null" },
                            }
                        }
                    }
                }
            }
        } }
    }
}

/// The result of a query (nothing for a blank query).
pub(super) fn result_panel(result: Option<&std::result::Result<Table, sql::SqlError>>) -> Html {
    html! {
        @match result {
            None => {},
            Some(Ok(t)) => div.panel {
                div.head {
                    span.title { "Result" }
                    span { (t.rows.len()) " rows" @if t.truncated { " (the first " (t.rows.len()) ")" } }
                }
                @if t.rows.is_empty() { div.empty { "No rows." } } @else { (data_table(t)) }
            },
            Some(Err(e)) => div.notice.error {
                b { (e.label()) } ": " (e.message())
                @if let Some(hint) = e.hint() { br; span.muted { (hint) } }
            },
        }
    }
}

/// An editable read-only SQL query that reruns on submit (`GET`, so the
/// query is in the URL and can be shared).
pub(super) fn query_box(action: &str, hidden: &[(&str, &str)], query: &str, hint: &Html) -> Html {
    html! {
        form.query method="get" action=(action) {
            @for (k, v) in hidden { input type="hidden" name=(k) value=(v); }
            // Tall enough for the query (no JavaScript to grow it).
            textarea name="q" spellcheck="false" aria-label="SQL query"
                rows=(query.lines().count().clamp(3, 20) + 1) { (query) }
            div.qbar {
                span.muted.hint { (hint) }
                span.spacer {}
                button.primary type="submit" { "Run" }
            }
        }
    }
}

/// A table's column changes (#48), above its row or text diff; nothing if
/// the columns are the same.
pub(super) fn column_diff_html(c: &ledge_rs_tables::ColumnDiff) -> Html {
    if c.is_empty() {
        return html! {};
    }
    html! {
        div.cols {
            span.muted { "Columns:" }
            @for (name, ty) in &c.added { span.chip.added title=(ty) { "+ " (name) " " span.faint { (ty) } } }
            @for (name, ty) in &c.removed { span.chip.removed title=(ty) { "− " (name) " " span.faint { (ty) } } }
            @for (name, old, new) in &c.retyped { span.chip.changed { (name) " " span.faint { (old) " → " (new) } } }
            @if c.reordered { span.chip.changed { "order changed" } }
        }
    }
}

/// Removed rows, then added rows (at most [`ROWS`] each), under one header.
pub(super) fn row_diff_table(d: &ledge_rs_tables::RowDiff) -> Result<Html, ledge_rs_tables::Error> {
    if d.is_empty() {
        return Ok(
            html! { div.empty { "Same rows; the bytes differ (order, formatting or metadata)." } },
        );
    }
    let columns: Vec<&String> = d.schema.fields().iter().map(|f| f.name()).collect();
    let numeric: Vec<bool> = d
        .schema
        .fields()
        .iter()
        .map(|f| f.data_type().is_numeric())
        .collect();
    let removed = ledge_rs_tables::display_rows(&d.removed, ROWS)?;
    let added = ledge_rs_tables::display_rows(&d.added, ROWS)?;
    let more = d.removed.num_rows() > ROWS || d.added.num_rows() > ROWS;
    let rows = removed
        .iter()
        .map(|r| ("row-del", "−", r))
        .chain(added.iter().map(|r| ("row-add", "+", r)));
    Ok(html! {
        div.scroll { table.grid.data {
            thead { tr { th.sign { "±" } @for (i, c) in columns.iter().enumerate() { th.num[numeric[i]] { (c) } } } }
            tbody { @for (class, sign, row) in rows {
                tr class=(class) {
                    td.sign { (sign) }
                    @for (i, v) in row.iter().enumerate() {
                        @match v { Some(v) => td.num[numeric[i]] { (v) }, None => td.null { "null" } }
                    }
                }
            } }
        } }
        @if more { div.empty { "Showing the first " (ROWS) " rows on each side." } }
    })
}

pub(super) fn commit_rows(ui: &Ui, repo: &str, commits: &[(CommitId, Commit)]) -> Html {
    html! {
        table.grid {
            thead { tr { th { "Commit" } th.x { "Message" } th { "Author" } th { "Committer" } th { "When" } } }
            tbody {
                @for (id, c) in commits {
                    @let id = id.to_string();
                    tr {
                        td { a.sha href=(ui.commit_url(repo, &id)) { (short(&id)) } }
                        td.x title=(c.message) { (c.message) @if c.parents.len() > 1 { " " span.chip.plain { "merge" } } }
                        td.mono { (author(c)) }
                        td.mono.muted { (c.committer) }
                        td.mono.muted title=(c.time_ms) { (ago(c.time_ms)) }
                    }
                }
            }
        }
    }
}

/// A count that stops at `limit` (design 0022): `1000+` if it was cut off.
pub(super) fn at_limit(count: usize, capped: bool, limit: usize) -> String {
    let more = if capped && count == limit { "+" } else { "" };
    format!("{count}{more}")
}
