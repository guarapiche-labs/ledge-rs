//! The repository list (`/`).

use super::{Html, Nav, Page, St, State, UiResult, Who, ago, html, short, src};

pub(crate) async fn home(State(ui): St, who: Who) -> UiResult<Html> {
    let names = src(&ui, &who).repos().await?;
    let mut rows = Vec::new();
    for name in &names {
        let r = src(&ui, &who).repo(name).await?;
        let branches = r.branches().await?.len();
        let head = r.log(r.default_branch(), 1).await?.into_iter().next();
        rows.push((name, r.default_branch().to_owned(), branches, head));
    }
    let body = html! {
        h1 { "Repositories" }
        p.sub { b { (names.len()) } " repositories" }
        div.panel {
            @if rows.is_empty() {
                div.empty { "No repositories yet. Create one with " code { "ledge" } ", the API or " code { "ledgers.Catalog" } "." }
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
    };
    Ok(Page::new(&ui, &who, Nav::Repos, "Repositories")
        .render(&body)
        .await)
}
