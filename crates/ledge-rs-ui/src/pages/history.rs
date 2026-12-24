//! History: the commit log, one commit with its diff, and a file's versions.

use super::compare::render_changes;
use super::files::BlobQuery;
use super::layout::{Nav, Page, Width};
use super::widgets::commit_rows;
use super::{
    Commit, CommitId, Deserialize, Entry, Html, Path, Query, St, State, UiResult, Who, ago, author,
    enc, html, short, size, src,
};

#[derive(Deserialize)]
pub(crate) struct LogQuery {
    #[serde(rename = "ref")]
    pub(super) reference: Option<String>,
    pub(super) limit: Option<usize>,
}

pub(crate) async fn log(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<LogQuery>,
) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let limit = q.limit.unwrap_or(100).min(1000);
    let commits = r.log(&reference, limit).await?;
    let body = html! {
        h1 { "Commits" }
        p.sub { "first-parent history of " b.mono { (reference) } }
        div.panel { (commit_rows(&ui, &name, &commits)) }
        @if commits.len() == limit {
            a.btn href={ (ui.log_url(&name, &reference)) "&limit=" (limit * 4) } { "More" }
        }
    };
    Ok(
        Page::new(&ui, &who, Nav::Commits, format!("{name}: commits"))
            .in_repo(&name, Some(&reference))
            .here("/log")
            .render(&body)
            .await,
    )
}

/// Versions of one file: the commits that changed it (core `history`).
/// `q`, the file view's query, is kept on the links to each version.
pub(crate) async fn history(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<BlobQuery>,
) -> UiResult<Html> {
    const VERSIONS: usize = 100;
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    // (commit, entry at that commit; None if the commit deleted it), newest first.
    let mut versions: Vec<(CommitId, Commit, Option<Entry>)> = Vec::new();
    for (id, c) in r.history(&reference, &q.path, VERSIONS).await? {
        let e = r.stat(&id.to_string(), &q.path).await?;
        versions.push((id, c, e));
    }
    let uq = q.q.as_deref().filter(|s| !s.trim().is_empty());
    let body = html! {
        h1.mono { (q.path) }
        p.sub {
            "versions on " b.mono { (reference) } " · " b { (versions.len()) } " changes"
            @if versions.len() == VERSIONS { " (the newest " (VERSIONS) ")" }
        }
        div.panel {
            @if versions.is_empty() { div.empty { "No committed versions in this range." } } @else {
                table.grid {
                    thead { tr { th { "Commit" } th.x { "Message" } th { "Author" } th { "Committed" } th.num { "Size" } th {} } }
                    tbody {
                        @for (i, (id, c, e)) in versions.iter().enumerate() {
                            @let id = id.to_string();
                            // the previous version, or (oldest shown) the commit before this one
                            @let prev = versions.get(i + 1).map(|v| v.0.to_string())
                                .or_else(|| c.parents.first().map(ToString::to_string));
                            tr {
                                td { a.sha href=(ui.commit_url(&name, &id)) { (short(&id)) } }
                                td.x title=(c.message) { (c.message) }
                                td.mono.muted { (author(c)) }
                                td.mono.muted { (ago(c.time_ms)) }
                                td.num { @if let Some(e) = e { (size(e.size)) } @else { span.chip.removed { "deleted" } } }
                                td {
                                    @if e.is_some() {
                                        a.btn href=(ui.blob_q_url(&name, &id, &q.path, uq)) { "View" } " "
                                    }
                                    @if let Some(p) = &prev {
                                        a.btn href={ (ui.compare_url(&name, p, &id)) "&file=" (enc(&q.path)) "#" (enc(&q.path)) } { "Diff vs previous" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(
        Page::new(&ui, &who, Nav::Files, format!("{}: history", q.path))
            .in_repo(&name, Some(&reference))
            .here(format!("/history?path={}", enc(&q.path)))
            .path(&name, &reference, &format!("{}/", q.path))
            .crumb(
                q.path.rsplit('/').next().unwrap_or(&q.path).to_owned(),
                Some(ui.blob_q_url(&name, &reference, &q.path, uq)),
            )
            .crumb("history", None)
            .render(&body)
            .await,
    )
}

pub(crate) async fn commit(
    State(ui): St,
    who: Who,
    Path((name, id)): Path<(String, String)>,
) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let cid = r.resolve(&id).await?;
    let c = r.commit_info(cid).await?;
    let full = cid.to_string();
    let changes = match c.parents.first() {
        Some(p) => r.diff(&p.to_string(), &full).await?,
        None => Vec::new(),
    };
    let base = c.parents.first().map(ToString::to_string);
    let files = render_changes(
        &ui,
        &name,
        r.as_ref(),
        base.as_deref(),
        &full,
        &changes,
        None,
    )
    .await?
    .html;
    let body = html! {
        h1 { (c.message) }
        p.sub {
            span.sha { (full) }
        }
        div.panel { table.grid { tbody {
            tr { td.muted { "Author" } td.mono { (author(&c)) } }
            tr { td.muted { "Committer" } td.mono { (c.committer) } }
            tr { td.muted { "When" } td.mono { (ago(c.time_ms)) } }
            tr { td.muted { "Parents" } td {
                @for p in &c.parents { a.sha href=(ui.commit_url(&name, &p.to_string())) { (short(&p.to_string())) } " " }
                @if c.parents.len() > 1 { span.muted { "(diff against the first parent)" } }
            } }
            @for (k, v) in &c.metadata { tr { td.muted.mono { (k) } td.mono { (v) } } }
        } } }
        form.bar {
            a.btn href=(ui.tree_url(&name, &full, "")) { "Browse files" }
            a.btn href=(ui.sql_url(&name, &full, "")) { "Query at this commit" }
        }
        (files)
    };
    Ok(Page::new(&ui, &who, Nav::Commits, c.message.clone())
        .in_repo(&name, None)
        .width(Width::Wide)
        .render(&body)
        .await)
}
