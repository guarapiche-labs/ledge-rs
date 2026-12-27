//! Compare and commit diffs: the changed-files tree and one bounded diff per file (#282).

use super::files::parent_dir;
use super::layout::{Nav, Page};
use super::widgets::{at_limit, column_diff_html, commit_rows, row_diff_table};
use super::{
    Bytes, Change, Commit, CommitId, Deserialize, Entry, FILE_DIFF_LINES, FILE_DIFF_TIME, HashMap,
    Html, Instant, MAX_DIFFED_FILES, MAX_LISTED_FILES, PAGE_DIFF_LINES, PAGE_DIFF_TIME, Path,
    Query, Repo, St, State, Ui, UiResult, Who, diff, diff_work, enc, html, short, size, sql, src,
};

#[derive(Deserialize)]
pub(crate) struct CompareQuery {
    pub(super) base: Option<String>,
    pub(super) head: Option<String>,
    /// The header's ref switcher: the same as `head`.
    #[serde(rename = "ref")]
    pub(super) reference: Option<String>,
    /// A file whose diff starts open (e.g. from a file's history).
    pub(super) file: Option<String>,
    /// `two-dot`: the two trees as they are. Otherwise three-dot: what
    /// `head` changed since its merge base with `base`.
    pub(super) mode: Option<String>,
}

/// Commits listed on the page.
const COMMITS: usize = 50;
/// Where the header's commit counts stop.
const COUNT_LIMIT: usize = 1000;

/// The commits on `head`'s first-parent history that `base` doesn't have,
/// newest first, at most [`COMMITS`]. Once one of them is in `base`'s
/// history, so are all older ones, so a binary search finds the first.
async fn commits_not_in(
    r: &dyn Repo,
    base: &str,
    head: &str,
) -> ledge_rs_core::Result<Vec<(CommitId, Commit)>> {
    let mut log = r.log(head, COMMITS).await?;
    let (mut new, mut end) = (0, log.len());
    while new < end {
        let mid = usize::midpoint(new, end);
        let id = log[mid].0.to_string();
        if r.ahead_behind(&id, base, 1).await?.ahead == 0 {
            end = mid;
        } else {
            new = mid + 1;
        }
    }
    log.truncate(new);
    Ok(log)
}

/// One line saying what `head` is compared with.
fn compared_with(
    ui: &Ui,
    name: &str,
    (base, head): (&str, &str),
    merge_base: Option<CommitId>,
    two_dot: bool,
) -> Html {
    html! {
        p.compared.muted {
            @if two_dot {
                "Every difference between the two. What changed only on " code { (base) } " shows as if " code { (head) } " had undone it."
            } @else if let Some(id) = merge_base {
                "What " code { (head) } " changed since it left " code { (base) } ", at "
                a.sha href=(ui.commit_url(name, &id.to_string())) { (short(&id.to_string())) } "."
            } @else {
                "These have no common history, so this is every difference between the two."
            }
        }
    }
}

/// The new commits, folded into one line.
fn commits_panel(ui: &Ui, name: &str, commits: &[(CommitId, Commit)]) -> Html {
    html! {
        @if !commits.is_empty() {
            details.panel.commits {
                summary.strip {
                    b { (commits.len()) @if commits.len() == COMMITS { "+" } @if commits.len() == 1 { " commit" } @else { " commits" } }
                    @for (id, c) in commits.iter().take(3) {
                        @let id = id.to_string();
                        span { a.sha href=(ui.commit_url(name, &id)) { (short(&id)) } " " (c.message) }
                    }
                    span.faint { "▾ all" }
                }
                (commit_rows(ui, name, commits))
            }
        }
    }
}

pub(crate) async fn compare(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<CompareQuery>,
) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let branches = r.branches().await?;
    let base = q.base.unwrap_or_else(|| r.default_branch().to_owned());
    let head = q.head.or(q.reference).unwrap_or_else(|| {
        branches
            .iter()
            .find(|b| **b != base)
            .cloned()
            .unwrap_or_else(|| base.clone())
    });
    let counts = r.ahead_behind(&head, &base, COUNT_LIMIT).await?;
    let new_commits = if counts.ahead == 0 {
        Vec::new()
    } else {
        commits_not_in(r.as_ref(), &base, &head).await?
    };
    let two_dot = q.mode.as_deref() == Some("two-dot");
    // What `head` is compared with: the merge base, or `base` itself when
    // asked, or when the histories don't meet.
    let left = match counts.merge_base {
        Some(id) if !two_dot => id.to_string(),
        _ => base.clone(),
    };
    let page = r.diff_page(&left, &head, None, MAX_LISTED_FILES).await?;
    let (changes, cut_off) = (page.items, page.next.is_some());
    let diffs = render_changes(
        &ui,
        &name,
        r.as_ref(),
        Some(&left),
        &head,
        &changes,
        q.file.as_deref(),
    )
    .await?;
    let mode = if two_dot { "&mode=two-dot" } else { "" };
    let n = |count| at_limit(count, counts.capped, COUNT_LIMIT);
    let select = |id: &str, current: &str| {
        html! {
            select id=(id) name=(id) {
                @if !branches.iter().any(|b| b == current) { option selected value=(current) { (current) } }
                @for b in &branches { option value=(b) selected[b == current] { (b) } }
            }
        }
    };
    let body = html! {
        div.headline {
            h1 { "Compare" }
            form.cmp method="get" action=(ui.repo_url(&name, "/compare")) {
                label for="base" { "base" } (select("base", &base))
                span.faint { "←" }
                label for="head" { "head" } (select("head", &head))
                @if two_dot { input type="hidden" name="mode" value="two-dot"; }
                button.primary type="submit" { "Compare" }
            }
            span.meta {
                b { (n(counts.ahead)) } @if counts.ahead == 1 { " commit ahead, " } @else { " commits ahead, " }
                (n(counts.behind)) " behind · "
                b { (changes.len()) @if cut_off { "+" } } " files · "
                span.plus { "+" (diffs.plus) } " " span.minus { "−" (diffs.minus) } " rows/lines"
            }
            div.actions {
                @if two_dot {
                    a.btn href=(ui.compare_url(&name, &base, &head)) title={ "Only what " (head) " changed since it left " (base) } { "Since the merge base" }
                } @else {
                    a.btn href={ (ui.compare_url(&name, &base, &head)) "&mode=two-dot" } title={ "Every difference, including what changed on " (base) } { "The two trees" }
                }
                a.btn href={ (ui.compare_url(&name, &head, &base)) (mode) } title="Compare the other way" { "Swap" }
            }
        }
        (compared_with(&ui, &name, (&base, &head), counts.merge_base, two_dot))
        (commits_panel(&ui, &name, &new_commits))
        @if cut_off {
            div.panel { div.empty {
                "Only the first " (MAX_LISTED_FILES) " changed files are shown. For all of them: "
                code { "ledge diff " (left) " " (head) }
            } }
        }
        (diffs.html)
    };
    let tags: Vec<String> = r.tags().await?.into_iter().map(|(t, _)| t).collect();
    Ok(
        Page::new(&ui, &who, Nav::Compare, format!("{name}: {base}...{head}"))
            .in_repo(&name, Some(&head))
            .with_refs(&branches, &tags)
            .here(format!("/compare?base={}{mode}", enc(&base)))
            .render(&body)
            .await,
    )
}

#[derive(Deserialize)]
pub(crate) struct ChangesQuery {
    /// The branch (default: the repository's default branch).
    #[serde(rename = "ref")]
    pub(super) reference: Option<String>,
    /// A file whose diff starts open.
    pub(super) file: Option<String>,
}

/// A branch's uncommitted changes and their diffs (#48): the branch's head
/// commit against the branch with its uncommitted changes.
pub(crate) async fn changes(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<ChangesQuery>,
) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let branches = r.branches().await?;
    let branch = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let head = r.resolve(&branch).await?.to_string();
    let changes = r.uncommitted(&branch).await?;
    let diffs = render_changes(
        &ui,
        &name,
        r.as_ref(),
        Some(&head),
        &branch,
        &changes,
        q.file.as_deref(),
    )
    .await?;
    let body = html! {
        div.headline {
            h1 { "Uncommitted changes" }
            span.meta {
                "on " span.chip.protected { (branch) } " over "
                a.sha href=(ui.commit_url(&name, &head)) { (short(&head)) } " · "
                b { (changes.len()) } @if changes.len() == 1 { " file · " } @else { " files · " }
                span.plus { "+" (diffs.plus) } " " span.minus { "−" (diffs.minus) } " rows/lines"
            }
        }
        @if changes.is_empty() {
            div.panel { div.empty { "No uncommitted changes on " code { (branch) } "." } }
        } @else {
            (diffs.html)
        }
    };
    let tags: Vec<String> = r.tags().await?.into_iter().map(|(t, _)| t).collect();
    Ok(Page::new(
        &ui,
        &who,
        Nav::Compare,
        format!("{name}: uncommitted on {branch}"),
    )
    .in_repo(&name, Some(&branch))
    .with_refs(&branches, &tags)
    .here("/changes".to_owned())
    .render(&body)
    .await)
}

fn kind(c: &Change) -> &'static str {
    match (&c.left, &c.right) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        _ => "changed",
    }
}

/// The contents of one side of a change, for its diff (the caller has
/// checked its size with [`diff_plan`]). A side that doesn't exist (added or
/// removed file) is empty. A storage error is an error: it must never render
/// as an empty file, which would show a made-up "every line deleted" diff
/// (#190).
async fn fetch(
    repo: &dyn Repo,
    reference: Option<&str>,
    path: &str,
    e: Option<&Entry>,
) -> ledge_rs_core::Result<Bytes> {
    match (reference, e) {
        (Some(r), Some(_)) => Ok(repo
            .get(r, path)
            .await?
            .ok_or_else(|| ledge_rs_core::Error::NotFound(format!("{path} at {r}")))?),
        _ => Ok(Bytes::new()),
    }
}

/// How a change is diffed, decided from the entry sizes before anything is
/// read (#282).
#[derive(Clone, Copy)]
enum Plan {
    /// A table whose versions together fit [`sql::MAX_INPUT`]: a row diff,
    /// or a text diff if the rows can't be compared and the text is small.
    Table(ledge_rs_tables::Format),
    /// Text of at most [`diff::MAX_TEXT`] per side.
    Text,
}

/// The plan for `c`, or the note shown instead of a diff, without reading
/// any data.
fn diff_plan(c: &Change) -> Result<Plan, Html> {
    let old = c.left.as_ref().map_or(0, |e| e.size);
    let new = c.right.as_ref().map_or(0, |e| e.size);
    if let Some(f) = sql::format_of(&c.path) {
        if old + new <= sql::MAX_INPUT {
            return Ok(Plan::Table(f));
        }
        return Err(html! { div.empty {
            "This table is too large to diff in the UI (" (size(old)) " → " (size(new))
            "; the UI reads at most " (size(sql::MAX_INPUT)) " per request). Compare its rows with "
            code { "ledge diff --rows" } " or " code { "diff_rows" } " in Python."
        } });
    }
    let max = diff::MAX_TEXT as u64;
    if old <= max && new <= max {
        Ok(Plan::Text)
    } else {
        Err(html! { div.empty { "Binary or large file: " (size(old)) " → " (size(new)) } })
    }
}

/// Changed files listed in the navigation column of a compare.
const NAV_FILES: usize = 1000;
/// With more diffs than this on a page, text diffs start collapsed (table
/// diffs and the file asked for stay open).
const OPEN_TEXT_DIFFS: usize = 6;

/// A compare's split view, and its total added and removed rows or lines.
pub(super) struct Diffs {
    pub(super) html: Html,
    pub(super) plus: usize,
    pub(super) minus: usize,
}

/// One file's diff panel.
struct FileDiff<'a> {
    change: &'a Change,
    content: Html,
    stats: (usize, usize),
    /// A row-level (table) diff.
    rows: bool,
}

/// The split view of a set of changes: the changed files as a tree on the
/// left, one collapsible diff per file on the right (design 0003).
pub(super) async fn render_changes(
    ui: &Ui,
    repo_name: &str,
    repo: &dyn Repo,
    base: Option<&str>,
    head: &str,
    changes: &[Change],
    open: Option<&str>,
) -> ledge_rs_core::Result<Diffs> {
    let mut diffs = Vec::new();
    let (mut plus, mut minus) = (0, 0);
    let page_deadline = Instant::now() + PAGE_DIFF_TIME;
    let mut lines_left = PAGE_DIFF_LINES;
    for c in changes.iter().take(MAX_DIFFED_FILES) {
        let (content, stats, rows) = match diff_plan(c) {
            Err(note) => (note, (0, 0), false),
            Ok(_) if Instant::now() >= page_deadline => (
                html! { div.empty {
                    "Not diffed: this page's diffs took " (PAGE_DIFF_TIME.as_secs())
                    " seconds already. View the file, or compare fewer files."
                } },
                (0, 0),
                false,
            ),
            Ok(plan) => {
                let old = fetch(repo, base, &c.path, c.left.as_ref()).await?;
                let new = fetch(repo, Some(head), &c.path, c.right.as_ref()).await?;
                let deadline = (Instant::now() + FILE_DIFF_TIME).min(page_deadline);
                let max_lines = FILE_DIFF_LINES.min(lines_left);
                let path = c.path.clone();
                let sides = (c.left.is_some(), c.right.is_some());
                let d = diff_work(move || {
                    file_diff(&path, plan, sides, &old, &new, deadline, max_lines)
                })
                .await;
                lines_left = lines_left.saturating_sub(d.lines);
                (d.html, d.stats, d.rows)
            }
        };
        plus += stats.0;
        minus += stats.1;
        diffs.push(FileDiff {
            change: c,
            content,
            stats,
            rows,
        });
    }
    let stats: HashMap<&str, (usize, usize)> = diffs
        .iter()
        .map(|d| (d.change.path.as_str(), d.stats))
        .collect();
    let collapse_text = diffs.len() > OPEN_TEXT_DIFFS;
    let k = kind;
    let html = html! {
        div.split {
            aside.side.panel {
                div.head {
                    span.title { "Changed files" } span { (changes.len()) }
                    span.spacer {}
                    span.stats { span.plus { "+" (plus) } span.minus { "−" (minus) } }
                }
                (changes_nav(changes, &stats))
            }
            div {
                @if changes.is_empty() { div.panel { div.empty { "No changes." } } }
                @for d in &diffs {
                    @let c = d.change;
                    @let link_ref = if c.right.is_some() { head } else { base.unwrap_or(head) };
                    details.file id=(enc(&c.path)) open[d.rows || !collapse_text || open == Some(c.path.as_str())] {
                        summary {
                            span.chip.(k(c)) { (k(c)) }
                            span.p { (c.path) }
                            @if d.rows { span.faint { "rows (multiset)" } }
                            span.r {
                                span.plus { "+" (d.stats.0) } span.minus { "−" (d.stats.1) }
                                a.btn href=(ui.blob_url(repo_name, link_ref, &c.path)) { "View" }
                            }
                        }
                        (d.content)
                    }
                }
                @if changes.len() > MAX_DIFFED_FILES {
                    p.muted { "Diffs are shown for the first " (MAX_DIFFED_FILES) " files." }
                }
            }
        }
    };
    Ok(Diffs { html, plus, minus })
}

/// The changed files as a tree, grouped by directory, each linked to its
/// diff (or listed only, past [`MAX_DIFFED_FILES`]).
fn changes_nav(changes: &[Change], stats: &HashMap<&str, (usize, usize)>) -> Html {
    let shown = &changes[..changes.len().min(NAV_FILES)];
    // Consecutive runs of files in the same directory (changes are in path order).
    let mut groups: Vec<(&str, Vec<&Change>)> = Vec::new();
    for c in shown {
        let dir = parent_dir(&c.path);
        match groups.last_mut() {
            Some((d, files)) if *d == dir => files.push(c),
            _ => groups.push((dir, vec![c])),
        }
    }
    let letter = |c: &Change| match kind(c) {
        "added" => "A",
        "removed" => "D",
        _ => "M",
    };
    let sum = |files: &[&Change]| {
        files.iter().fold((0, 0), |(p, m), c| {
            let (a, b) = stats.get(c.path.as_str()).copied().unwrap_or_default();
            (p + a, m + b)
        })
    };
    let stat = |(p, m): (usize, usize)| {
        html! { span.stat { @if p > 0 { span.plus { "+" (p) } } " " @if m > 0 { span.minus { "−" (m) } } } }
    };
    html! {
        nav.tree.changes aria-label="Changed files" {
            @for (dir, files) in &groups {
                @if !dir.is_empty() {
                    a.item href={ "#" (enc(&files[0].path)) } title=(dir) {
                        span.ic { "▾" } span.tname { (dir) } (stat(sum(files)))
                    }
                }
                @for c in files {
                    a.item.d1[!dir.is_empty()] href={ "#" (enc(&c.path)) } title=(c.path) {
                        span.chip.plain.letter.(kind(c)) { (letter(c)) }
                        span.tname { (&c.path[dir.len()..]) }
                        @if let Some(s) = stats.get(c.path.as_str()) { (stat(*s)) }
                    }
                }
            }
            @if changes.len() > shown.len() {
                div.item.more { "and " (changes.len() - shown.len()) " more" }
            }
        }
    }
}

/// One file's diff: row-level for tables, unified for text, a summary
/// otherwise. Returns (markup, (added, removed)).
/// One file's diff, as computed by [`file_diff`].
struct DiffOut {
    html: Html,
    /// Rows or lines added and removed.
    stats: (usize, usize),
    /// A row-level (table) diff.
    rows: bool,
    /// Text lines rendered.
    lines: usize,
}

/// Diff the two versions of `path` (`sides`: which exist) as `plan` says.
/// CPU-bound: run it with [`diff_work`]. A text diff stops looking for the
/// shortest diff at `deadline`, and renders at most `max_lines` lines.
fn file_diff(
    path: &str,
    plan: Plan,
    sides: (bool, bool),
    old: &Bytes,
    new: &Bytes,
    deadline: Instant,
    max_lines: usize,
) -> DiffOut {
    // A table's column changes (#48), shown above whichever diff follows.
    let mut columns = html! {};
    if let Plan::Table(f) = plan {
        let old_side = sides.0.then(|| old.clone());
        let new_side = sides.1.then(|| new.clone());
        if let Ok(t) = ledge_rs_tables::diff_tables(path, f, old_side, new_side) {
            columns = column_diff_html(&t.columns);
            // Not comparable as tables (e.g. changed columns): fall back to text.
            if let Ok(d) = &t.rows
                && let Ok(m) = row_diff_table(d)
            {
                return DiffOut {
                    html: html! { (columns) (m) },
                    stats: (d.added.num_rows(), d.removed.num_rows()),
                    rows: true,
                    lines: 0,
                };
            }
        }
    }
    match (diff::as_text(old), diff::as_text(new)) {
        (Some(o), Some(n)) => {
            let u = diff::unified(o, n, deadline, max_lines);
            DiffOut {
                html: html! { (columns) (u.html) },
                stats: (u.plus, u.minus),
                rows: false,
                lines: u.lines,
            }
        }
        _ => DiffOut {
            html: html! { div.empty { "Binary or large file: " (size(old.len() as u64)) " → " (size(new.len() as u64)) } },
            stats: (0, 0),
            rows: false,
            lines: 0,
        },
    }
}
