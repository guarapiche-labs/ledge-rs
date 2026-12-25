//! The repository list (`/`).

use futures::{StreamExt, TryStreamExt};

use super::{
    Deserialize, Html, Nav, Page, Query, St, State, UiResult, Who, ago, enc, html, short, src,
};

/// Repositories per page of the list (#287).
pub(super) const REPO_PAGE: usize = 50;
/// Repositories whose branches and head are read at once.
const REPO_FETCHES: usize = 8;

#[derive(Deserialize)]
pub(crate) struct HomeQuery {
    /// Continue the list after this repository (the previous page's last).
    after: Option<String>,
}

pub(crate) async fn home(State(ui): St, who: Who, Query(q): Query<HomeQuery>) -> UiResult<Html> {
    let source = src(&ui, &who);
    let mut names = source.repos().await?;
    names.sort();
    let total = names.len();
    // One page, by name: each row costs a few storage requests (#287).
    let start = q
        .after
        .as_deref()
        .map_or(0, |a| names.partition_point(|n| n.as_str() <= a));
    let page: Vec<String> = names.iter().skip(start).take(REPO_PAGE).cloned().collect();
    let next = (start + page.len() < total)
        .then(|| page.last().cloned())
        .flatten();
    let rows: Vec<_> = futures::stream::iter(page.clone().into_iter().map(|name| {
        let source = source.clone();
        async move {
            let r = source.repo(&name).await?;
            let branches = r.branches().await?.len();
            let head = r.log(r.default_branch(), 1).await?.into_iter().next();
            let default = r.default_branch().to_owned();
            Ok::<_, crate::UiError>((name, default, branches, head))
        }
    }))
    .buffered(REPO_FETCHES)
    .try_collect()
    .await?;
    let body = html! {
        h1 { "Repositories" }
        p.sub {
            b { (total) } " repositories"
            @if total > REPO_PAGE { " · " (start + 1) "–" (start + page.len()) " shown" }
        }
        div.panel {
            @if rows.is_empty() && total == 0 {
                div.empty { "No repositories yet. Create one with " code { "ledge" } ", the API or " code { "ledgers.Catalog" } "." }
            } @else if rows.is_empty() {
                div.empty { "No repositories after " code { (q.after.as_deref().unwrap_or_default()) } ". " a href={ (ui.base) "/" } { "Back to the start" } }
            } @else {
                table.grid {
                    thead { tr { th { "Repository" } th { "Default branch" } th.num { "Branches" } th.x { "Last commit" } th { "When" } } }
                    tbody {
                        @for (name, default, branches, head) in &rows {
                            tr {
                                td { a href=(ui.repo_url(name, "")) { b { (name) } } }
                                td { span.chip.protected { (default) } }
                                td.num { (branches) }
                                @if let Some((id, c)) = head {
                                    td.x title=(c.message) { a.sha href=(ui.commit_url(name, &id.to_string())) { (short(&id.to_string())) } " " (c.message) }
                                    td.mono.muted { (ago(c.time_ms)) }
                                } @else { td {} td {} }
                            }
                        }
                    }
                }
            }
        }
        @if q.after.is_some() || next.is_some() {
            p {
                @if q.after.is_some() { a.btn href={ (ui.base) "/" } { "← First page" } }
                @if let Some(next) = &next { a.btn href={ (ui.base) "/?after=" (enc(next)) } { "Next page →" } }
            }
        }
    };
    Ok(Page::new(&ui, &who, Nav::Repos, "Repositories")
        .render(&body)
        .await)
}
