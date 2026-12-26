//! A repository's Overview: branches and how each relates to the default branch
//! (ahead, behind, merged), and recent activity.

use futures::{StreamExt, TryStreamExt};

use super::layout::{Nav, Page};
use super::{
    Commit, CommitId, Error, Extension, HashMap, Html, Path, Repo, St, State, Ui, UiResult, Who,
    ago, author, enc, glob, html, short, src,
};

/// Where each count stops; a side with more shows `1000+`.
const RELATION_LIMIT: usize = 1000;
/// Branches whose ahead/behind counts the Overview computes.
const RELATION_BRANCHES: usize = 50;
/// Branches compared at once.
const RELATION_CONCURRENCY: usize = 8;
/// Commits listed under "Recent activity".
const RECENT: usize = 8;

/// How a branch relates to the default branch.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Relation {
    /// At the same commit.
    Same,
    /// The default branch has everything the branch has, and this many
    /// commits more.
    Merged { behind: usize, capped: bool },
    /// Commits only on the branch, and only on the default branch. With
    /// `capped`, a count at [`RELATION_LIMIT`] means "at least".
    Counts {
        ahead: usize,
        behind: usize,
        capped: bool,
    },
    /// No common history.
    Unrelated,
}

/// Ahead/behind the default branch for each `(branch, head)`, as git counts
/// them (design 0022), for the first [`RELATION_BRANCHES`].
pub(super) async fn relations(
    repo: &dyn Repo,
    default: &str,
    heads: &[(&str, CommitId)],
) -> ledge_rs_core::Result<HashMap<String, Relation>> {
    let main = repo.resolve(default).await?.to_string();
    let main = main.as_str();
    let heads: Vec<(String, CommitId)> = heads
        .iter()
        .take(RELATION_BRANCHES)
        .map(|(name, head)| ((*name).to_owned(), *head))
        .collect();
    futures::stream::iter(heads)
        .map(|(name, head)| async move {
            let head = head.to_string();
            if head == main {
                return Ok((name, Relation::Same));
            }
            let c = repo.ahead_behind(&head, main, RELATION_LIMIT).await?;
            let relation = if c.ahead == 0 {
                Relation::Merged {
                    behind: c.behind,
                    capped: c.capped,
                }
            } else if c.capped || c.merge_base.is_some() {
                Relation::Counts {
                    ahead: c.ahead,
                    behind: c.behind,
                    capped: c.capped,
                }
            } else {
                Relation::Unrelated
            };
            Ok((name, relation))
        })
        .buffer_unordered(RELATION_CONCURRENCY)
        .try_collect()
        .await
}

fn relation_html(r: Option<&Relation>) -> Html {
    let n = |count: usize, capped: bool| {
        let more = if capped && count == RELATION_LIMIT {
            "+"
        } else {
            ""
        };
        format!("{count}{more}")
    };
    html! {
        @match r {
            Some(Relation::Same) => span.faint { "up to date" },
            Some(Relation::Merged { behind, capped }) => span.chip.plain title={ "nothing left to merge; " (n(*behind, *capped)) " behind" } { "merged" },
            Some(Relation::Counts { ahead, behind, capped }) => span.mono title={ (n(*ahead, *capped)) " ahead, " (n(*behind, *capped)) " behind" } {
                span.plus { (n(*ahead, *capped)) " ↑" } " "
                span.muted[*behind > 0].faint[*behind == 0] { (n(*behind, *capped)) " ↓" }
            },
            Some(Relation::Unrelated) => span.faint title="no common history" { "—" },
            None => {},
        }
    }
}

/// The Overview's side column: recent activity, tags and settings.
fn overview_side(
    ui: &Ui,
    name: &str,
    default: &str,
    recent: &[(CommitId, Commit)],
    tags: &[(String, CommitId)],
    protected: &[String],
    who: &Who,
) -> Html {
    html! {
        aside {
            div.panel {
                div.head { span.title { "Recent activity on " (default) } span.spacer {} a.muted href=(ui.log_url(name, default)) { "all →" } }
                table.grid { tbody { @for (id, c) in recent {
                    @let id = id.to_string();
                    tr {
                        td { a.sha href=(ui.commit_url(name, &id)) { (short(&id)) } }
                        td.x title=(c.message) { (c.message) }
                        td.mono.muted { (ago(c.time_ms)) }
                    }
                } } }
            }
            @if !tags.is_empty() {
                div.panel {
                    div.head { span.title { "Tags" } span { (tags.len()) } }
                    table.grid { tbody { @for (t, id) in tags {
                        @let id = id.to_string();
                        tr {
                            td.mono.x { a href=(ui.tree_url(name, t, "")) { (t) } }
                            td { a.sha href=(ui.commit_url(name, &id)) { (short(&id)) } }
                        }
                    } } }
                }
            }
            div.panel {
                div.head { span.title { "Repository" } }
                dl.kv {
                    dt { "Default branch" } dd.mono { (default) }
                    dt { "Protected" } dd.mono { @if protected.is_empty() { span.faint { "none" } } @else { (protected.join(", ")) } }
                    @if let Some(v) = who.as_ref().map(|Extension(v)| v) { dt { "Signed in as" } dd { (v.name) } }
                }
            }
        }
    }
}

/// A repository's overview: its branches with how each relates to the
/// default branch, recent activity, tags and settings (design 0003).
pub(crate) async fn repo(State(ui): St, who: Who, Path(name): Path<String>) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let default = r.default_branch().to_owned();
    let protected = r.protected_branches().await?;
    let mut branches = Vec::new();
    for b in r.branches().await? {
        let (id, c) = r
            .log(&b, 1)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(format!("branch {b}")))?;
        let dirty = r.uncommitted(&b).await?.len();
        let is_protected = protected.iter().any(|p| glob(p, &b));
        branches.push((b, id, c, dirty, is_protected));
    }
    // The default branch first, then the most recently changed.
    branches.sort_by_key(|(b, _, c, ..)| (*b != default, std::cmp::Reverse(c.time_ms)));
    let names: Vec<String> = {
        let mut n: Vec<String> = branches.iter().map(|(b, ..)| b.clone()).collect();
        n.sort();
        n
    };
    let heads: Vec<(&str, CommitId)> = branches
        .iter()
        .map(|(b, id, ..)| (b.as_str(), *id))
        .collect();
    let rel = relations(r.as_ref(), &default, &heads).await?;
    let recent = r.log(&default, RECENT).await?;
    let tags = r.tags().await?;
    let body = html! {
        div.headline {
            h1 { (name) }
            span.meta {
                "default branch " b.mono { (default) } " · "
                b { (branches.len()) } @if branches.len() == 1 { " branch · " } @else { " branches · " }
                b { (tags.len()) } @if tags.len() == 1 { " tag" } @else { " tags" }
            }
            div.actions {
                a.btn href=(ui.tree_url(&name, &default, "")) { "Browse files" }
                a.btn href=(ui.repo_url(&name, &format!("/sql?ref={}", enc(&default)))) { "SQL Studio" }
            }
        }
        div.split.r {
            div.panel {
                div.head { span.title { "Branches" } span { (branches.len()) } }
                table.grid {
                    thead { tr { th { "Branch" } th { "Head" } th.x { "Last commit" } th { "When" } th { "vs " (default) } th {} } }
                    tbody {
                        @for (b, id, c, dirty, prot) in &branches {
                            @let id = id.to_string();
                            tr {
                                td.mono {
                                    a href=(ui.tree_url(&name, b, "")) { (b) }
                                    @if *prot { " " span.chip.plain.prot { "protected" } }
                                    @if *dirty > 0 { " " a.chip.changed href=(ui.changes_url(&name, b)) title="uncommitted changes" { (dirty) " uncommitted" } }
                                }
                                td { a.sha href=(ui.commit_url(&name, &id)) { (short(&id)) } }
                                td.x title={ (c.message) " (" (author(c)) ")" } { (c.message) }
                                td.mono.muted { (ago(c.time_ms)) }
                                td { @if *b != default { (relation_html(rel.get(b.as_str()))) } }
                                td { @if *b != default {
                                    a.btn href=(ui.compare_url(&name, &default, b)) { "Compare" }
                                } }
                            }
                        }
                    }
                }
                @if branches.len() > RELATION_BRANCHES {
                    div.empty { "Ahead/behind is shown for the " (RELATION_BRANCHES) " most recently changed branches." }
                }
            }
            (overview_side(&ui, &name, &default, &recent, &tags, &protected, &who))
        }
    };
    Ok(Page::new(&ui, &who, Nav::Overview, name.clone())
        .in_repo(&name, Some(&default))
        .with_refs(&names, tags.iter().map(|(t, _)| t))
        .render(&body)
        .await)
}
