//! A repository's Overview: branches and how each relates to the default branch
//! (ahead, behind, merged), and recent activity.

use super::layout::{Nav, Page};
use super::{
    Commit, CommitId, Error, Extension, HashMap, Html, Path, Repo, St, State, Ui, UiResult, Who,
    ago, author, enc, glob, html, short, src,
};

/// How far a branch's ancestry is searched against the default branch.
const RELATION_DEPTH: usize = 200;
/// Branches whose ahead/behind counts the Overview computes.
const RELATION_BRANCHES: usize = 50;
/// Commits listed under "Recent activity".
const RECENT: usize = 8;

/// How a branch relates to the default branch.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Relation {
    /// At the same commit.
    Same,
    /// Its head is in the default branch's history through a merge.
    Merged,
    /// First-parent commits only on the branch, and only on the default branch.
    Counts { ahead: usize, behind: usize },
    /// No common commit within [`RELATION_DEPTH`].
    Unknown,
}

/// Ahead/behind the default branch for each `(branch, head)`: the default
/// branch's first-parent chain and its full history (both bounded), then a
/// first-parent walk from each head until it meets that chain.
pub(super) async fn relations(
    repo: &dyn Repo,
    default: &str,
    heads: &[(&str, CommitId)],
) -> ledge_rs_core::Result<HashMap<String, Relation>> {
    let chain = repo.log(default, RELATION_DEPTH).await?;
    let Some(main_head) = chain.first().map(|(id, _)| *id) else {
        return Ok(HashMap::new());
    };
    let pos: HashMap<CommitId, usize> = chain
        .iter()
        .enumerate()
        .map(|(i, (id, _))| (*id, i))
        .collect();
    let mut known: HashMap<CommitId, Commit> = chain.into_iter().collect();
    // Every ancestor of the default branch, through merges too (bounded).
    let mut history = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::from([main_head]);
    while let Some(id) = queue.pop_front() {
        if history.len() >= 4 * RELATION_DEPTH || !history.insert(id) {
            continue;
        }
        queue.extend(parents(repo, &mut known, id).await?);
    }
    let mut out = HashMap::new();
    for (b, head) in heads.iter().take(RELATION_BRANCHES) {
        let rel = if *head == main_head {
            Relation::Same
        } else if let Some(&behind) = pos.get(head) {
            Relation::Counts { ahead: 0, behind }
        } else if history.contains(head) {
            Relation::Merged
        } else {
            let (mut id, mut ahead) = (*head, 0);
            loop {
                if let Some(&behind) = pos.get(&id) {
                    break Relation::Counts { ahead, behind };
                }
                if ahead >= RELATION_DEPTH {
                    break Relation::Unknown;
                }
                match parents(repo, &mut known, id).await?.first() {
                    Some(p) => {
                        id = *p;
                        ahead += 1;
                    }
                    None => break Relation::Unknown,
                }
            }
        };
        out.insert((*b).to_owned(), rel);
    }
    Ok(out)
}

/// A commit's parents, read once per page.
async fn parents(
    repo: &dyn Repo,
    known: &mut HashMap<CommitId, Commit>,
    id: CommitId,
) -> ledge_rs_core::Result<Vec<CommitId>> {
    if let std::collections::hash_map::Entry::Vacant(e) = known.entry(id) {
        e.insert(repo.commit_info(id).await?);
    }
    Ok(known[&id].parents.clone())
}

fn relation_html(r: Option<&Relation>) -> Html {
    html! {
        @match r {
            Some(Relation::Same) => span.faint { "up to date" },
            Some(Relation::Merged) => span.chip.plain { "merged" },
            Some(Relation::Counts { ahead, behind }) => span.mono title={ (ahead) " ahead, " (behind) " behind" } {
                span.plus[*ahead > 0].faint[*ahead == 0] { (ahead) " ↑" } " "
                span.muted[*behind > 0].faint[*behind == 0] { (behind) " ↓" }
            },
            Some(Relation::Unknown) => span.faint title={ "no common commit in the last " (RELATION_DEPTH) } { "—" },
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
