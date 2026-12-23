//! Page handlers and the shared layout.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use ledge_rs_core::{Change, Commit, CommitId, Entry, Error, Listing, Repo, glob_match as glob};
use maud::{DOCTYPE, Html, html};
use serde::Deserialize;

use crate::sql::{self, Table};
use crate::{Ui, UiResult, Viewer, diff};

type St = State<Arc<Ui>>;
type Who = Option<Extension<Viewer>>;

/// Files with a full diff on one compare page; the rest are listed only.
const MAX_DIFFED_FILES: usize = 50;
/// Rows shown per table preview or row diff.
const ROWS: usize = 200;
/// Rows a query returns (file view and SQL Studio).
const RESULT_ROWS: usize = 1000;
/// Entries per directory, in the tree column and per page of the Files table.
const DIR_PAGE: usize = 200;
/// Commits searched for when a file last changed (file view, Files, SQL).
const LAST_CHANGE_DEPTH: usize = 50;
/// Versions listed next to a file.
const VERSION_ROWS: usize = 12;
/// Bytes previewed from the start of a file that isn't a table (#282).
const PREVIEW_BYTES: u64 = 64 * 1024;

// Diff bounds (#282, agreed with Gian 2026-12-23): a page of diffs costs at
// most a few seconds of CPU and a few MB of HTML, whatever the files.
/// Time one text diff may take before it approximates.
const FILE_DIFF_TIME: Duration = Duration::from_secs(2);
/// Time all diffs of one page may take; files past it are listed only.
const PAGE_DIFF_TIME: Duration = Duration::from_secs(10);
/// Lines rendered per text diff.
const FILE_DIFF_LINES: usize = 2_000;
/// Lines rendered per page of text diffs.
const PAGE_DIFF_LINES: usize = 10_000;

fn cpus() -> usize {
    std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get)
}

/// Diffs computed at once in this process. They run on blocking threads, so
/// they never hold up the async workers that serve other requests (#282).
static DIFF_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(cpus().max(2)));

/// SQL queries run at once in this process. `DataFusion` runs on the async
/// workers, so half of them at most (#282).
#[cfg(feature = "sql")]
static SQL_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new((cpus() / 2).max(1)));

/// Run `f` (a diff) on a blocking thread, at most [`DIFF_SLOTS`] at a time.
async fn diff_work<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let _slot = DIFF_SLOTS
        .acquire()
        .await
        .expect("the semaphore is never closed");
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
}

// ---- helpers -------------------------------------------------------------------

/// The repositories as the current viewer may see them.
fn src(ui: &Ui, who: &Who) -> Arc<dyn crate::RepoSource> {
    who.as_ref()
        .and_then(|Extension(v)| v.source.clone())
        .unwrap_or_else(|| ui.source.clone())
}

/// Percent-encode a query-string value.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn short(id: &str) -> &str {
    &id[..id.len().min(10)]
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// "5m ago" style.
fn ago(ms: i64) -> String {
    let s = (now_ms() - ms).max(0) / 1000;
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86_400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

fn size(n: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let f = n as f64;
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KiB", f / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MiB", f / 1_048_576.0),
        _ => format!("{:.1} GiB", f / 1_073_741_824.0),
    }
}

fn author(c: &Commit) -> &str {
    c.author.as_deref().unwrap_or(&c.committer)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Nav {
    Repos,
    Overview,
    Files,
    Commits,
    Compare,
    Sql,
}

/// How much of the window a page uses (design 0003, layout v1).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Width {
    /// Reading pages: capped and centred.
    Read,
    /// Data pages: wider (1,600 px), also centred.
    Wide,
}

/// Entries in the ref switcher's menu, per kind.
const REF_MENU: usize = 30;

struct Page<'a> {
    ui: &'a Ui,
    who: &'a Who,
    repo: Option<&'a str>,
    reference: Option<&'a str>,
    /// This page under the repository (path and query without `ref`), so
    /// the ref switcher can reload it at another ref.
    here: String,
    nav: Nav,
    width: Width,
    title: String,
    crumbs: Vec<(String, Option<String>)>,
    /// Branches and tags the handler already listed, for the ref switcher.
    refs: Option<(Vec<String>, Vec<String>)>,
}

impl<'a> Page<'a> {
    fn new(ui: &'a Ui, who: &'a Who, nav: Nav, title: impl Into<String>) -> Self {
        let width = match nav {
            Nav::Files | Nav::Compare | Nav::Sql => Width::Wide,
            Nav::Repos | Nav::Overview | Nav::Commits => Width::Read,
        };
        Self {
            ui,
            who,
            repo: None,
            reference: None,
            here: "/tree".into(),
            nav,
            width,
            title: title.into(),
            crumbs: Vec::new(),
            refs: None,
        }
    }

    /// Reuse branches and tags the handler already listed, instead of
    /// listing them again for the ref switcher (AR-14).
    fn with_refs<'t>(
        mut self,
        branches: &[String],
        tags: impl IntoIterator<Item = &'t String>,
    ) -> Self {
        let b = branches.iter().take(REF_MENU).cloned().collect();
        let t = tags.into_iter().take(REF_MENU).cloned().collect();
        self.refs = Some((b, t));
        self
    }

    fn in_repo(mut self, repo: &'a str, reference: Option<&'a str>) -> Self {
        self.repo = Some(repo);
        self.reference = reference;
        self
    }

    /// The page to reload when another ref is picked (default: Files).
    fn here(mut self, here: impl Into<String>) -> Self {
        self.here = here.into();
        self
    }

    fn width(mut self, width: Width) -> Self {
        self.width = width;
        self
    }

    fn crumb(mut self, label: impl Into<String>, href: Option<String>) -> Self {
        self.crumbs.push((label.into(), href));
        self
    }

    /// Crumbs for `path` at `reference` (see [`path_crumbs`]).
    fn path(mut self, repo: &str, reference: &str, path: &str) -> Self {
        self.crumbs
            .extend(path_crumbs(self.ui, repo, reference, path));
        self
    }

    fn viewer(&self) -> Option<&Viewer> {
        self.who.as_ref().map(|Extension(v)| v)
    }

    /// `here` at ref `r`.
    fn at(&self, repo: &str, r: &str) -> String {
        let sep = if self.here.contains('?') { '&' } else { '?' };
        self.ui
            .repo_url(repo, &format!("{}{sep}ref={}", self.here, enc(r)))
    }

    /// Branches and tags for the ref switcher (empty on error: the menu is a convenience).
    async fn refs(&self, repo: &str) -> (Vec<String>, Vec<String>) {
        let Ok(r) = src(self.ui, self.who).repo(repo).await else {
            return (Vec::new(), Vec::new());
        };
        let (b, t) = (r.branches().await, r.tags().await);
        let mut branches = b.unwrap_or_default();
        branches.truncate(REF_MENU);
        let mut tags: Vec<String> = t.unwrap_or_default().into_iter().map(|(n, _)| n).collect();
        tags.truncate(REF_MENU);
        (branches, tags)
    }

    async fn render(mut self, body: &Html) -> Html {
        let base = &self.ui.base;
        let (branches, tags) = match (self.refs.take(), self.repo) {
            (Some(refs), _) => refs,
            (None, Some(repo)) => self.refs(repo).await,
            (None, None) => (Vec::new(), Vec::new()),
        };
        let tab = |nav: Nav, href: String, label: &str| {
            html! { a.on[self.nav == nav] href=(href) { (label) } }
        };
        html! {
            (DOCTYPE)
            html lang="en" {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width, initial-scale=1";
                    title { (self.title) " · ledge" }
                    link rel="stylesheet" href={ (base) "/style.css" };
                    link rel="icon" type="image/svg+xml" href={ (base) "/isotype.svg" };
                }
                body {
                    header.appbar {
                        a.brand href=(base) title={ "ledge v" (ledge_rs_core::VERSION) } { img src={ (base) "/isotype.svg" } alt="" width="43" height="22"; span { "ledge" } }
                        details.switch.menu {
                            summary { span.k { "repo" } (self.repo.unwrap_or("all")) span.caret { "▾" } }
                            div.pop {
                                @if let Some(repo) = self.repo {
                                    a.on href=(self.ui.repo_url(repo, "")) { (repo) }
                                }
                                a href=(base) { "All repositories →" }
                            }
                        }
                        @if let Some(repo) = self.repo {
                            span.slash { "/" }
                            @let current = self.reference.unwrap_or("");
                            details.switch.menu {
                                summary {
                                    span.k { @if tags.iter().any(|t| t == current) { "tag" } @else if branches.iter().any(|b| b == current) || current.is_empty() { "branch" } @else { "ref" } }
                                    span.mono { @if current.is_empty() { "default" } @else { (current) } }
                                    span.caret { "▾" }
                                }
                                div.pop {
                                    form method="get" action=(self.ui.repo_url(repo, "/goto")) {
                                        input type="hidden" name="to" value=(self.here);
                                        input name="ref" placeholder="branch, tag, commit or main~3" value=(current) aria-label="Ref";
                                    }
                                    @if !branches.is_empty() { div.cap { "Branches" } }
                                    @for b in &branches { a.on[b == current] href=(self.at(repo, b)) { (b) } }
                                    @if !tags.is_empty() { div.cap { "Tags" } }
                                    @for t in &tags { a.on[t == current] href=(self.at(repo, t)) { (t) } }
                                }
                            }
                        }
                        span.grow {}
                        @if let Some(repo) = self.repo {
                            form.search method="get" action=(self.ui.repo_url(repo, "/goto")) {
                                @if let Some(r) = self.reference { input type="hidden" name="ref" value=(r); }
                                input type="search" name="q" placeholder="Go to file, branch or commit…" aria-label="Go to";
                            }
                        }
                        @if let Some(v) = self.viewer() {
                            span.who title={ "Signed in as " (v.name) } { (v.name) }
                            @if let Some(out) = &v.logout {
                                form.out method="post" action=(out) { button type="submit" { "Sign out" } }
                            }
                        }
                    }
                    @if let Some(repo) = self.repo {
                        @let r = self.reference.unwrap_or("");
                        @let q = if r.is_empty() { String::new() } else { format!("?ref={}", enc(r)) };
                        nav.rtabs { div.col.read[self.width == Width::Read].wide[self.width == Width::Wide] {
                            (tab(Nav::Overview, self.ui.repo_url(repo, ""), "Overview"))
                            (tab(Nav::Files, self.ui.repo_url(repo, &format!("/tree{q}")), "Files"))
                            (tab(Nav::Commits, self.ui.repo_url(repo, &format!("/log{q}")), "Commits"))
                            (tab(Nav::Compare, self.ui.repo_url(repo, &if r.is_empty() { "/compare".to_owned() } else { format!("/compare?head={}", enc(r)) }), "Compare"))
                            (tab(Nav::Sql, self.ui.repo_url(repo, &format!("/sql{q}")), "SQL Studio"))
                        } }
                    }
                    main.page.read[self.width == Width::Read].wide[self.width == Width::Wide] {
                        @if !self.crumbs.is_empty() { (crumbs_html(&self.crumbs)) }
                        (body)
                    }
                }
            }
        }
    }
}

/// Crumbs for `path` at `reference`: the repository root, then each
/// directory (linked to Files), then the last segment (not linked).
fn path_crumbs(ui: &Ui, repo: &str, reference: &str, path: &str) -> Vec<(String, Option<String>)> {
    let mut out = vec![(repo.to_owned(), Some(ui.tree_url(repo, reference, "")))];
    let parts: Vec<&str> = path
        .trim_end_matches('/')
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    let mut dir = String::new();
    for (i, part) in parts.iter().enumerate() {
        dir.push_str(part);
        dir.push('/');
        let href = (i + 1 < parts.len()).then(|| ui.tree_url(repo, reference, &dir));
        out.push(((*part).to_owned(), href));
    }
    out
}

/// A path line: every segment but the last is a link.
fn crumbs_html(crumbs: &[(String, Option<String>)]) -> Html {
    html! {
        div.path {
            @for (i, (label, href)) in crumbs.iter().enumerate() {
                @if i > 0 { span.sep { "/" } }
                @match href {
                    Some(h) => a href=(h) { (label) },
                    None => b { (label) },
                }
            }
        }
    }
}

impl Ui {
    fn repo_url(&self, repo: &str, rest: &str) -> String {
        format!("{}/r/{}{rest}", self.base, enc(repo))
    }
    fn tree_url(&self, repo: &str, r: &str, path: &str) -> String {
        self.repo_url(repo, &format!("/tree?ref={}&path={}", enc(r), enc(path)))
    }
    fn blob_url(&self, repo: &str, r: &str, path: &str) -> String {
        self.repo_url(repo, &format!("/blob?ref={}&path={}", enc(r), enc(path)))
    }
    /// The file view, keeping the user's query (if any) on another version.
    fn blob_q_url(&self, repo: &str, r: &str, path: &str, q: Option<&str>) -> String {
        match q {
            Some(q) => format!("{}&q={}", self.blob_url(repo, r, path), enc(q)),
            None => self.blob_url(repo, r, path),
        }
    }
    fn history_url(&self, repo: &str, r: &str, path: &str, q: Option<&str>) -> String {
        let mut url = self.repo_url(repo, &format!("/history?ref={}&path={}", enc(r), enc(path)));
        if let Some(q) = q {
            let _ = write!(url, "&q={}", enc(q));
        }
        url
    }
    fn commit_url(&self, repo: &str, id: &str) -> String {
        self.repo_url(repo, &format!("/commit/{id}"))
    }
    fn log_url(&self, repo: &str, r: &str) -> String {
        self.repo_url(repo, &format!("/log?ref={}", enc(r)))
    }
    fn compare_url(&self, repo: &str, base: &str, head: &str) -> String {
        self.repo_url(
            repo,
            &format!("/compare?base={}&head={}", enc(base), enc(head)),
        )
    }
    fn sql_url(&self, repo: &str, r: &str, q: &str) -> String {
        self.repo_url(repo, &format!("/sql?ref={}&q={}", enc(r), enc(q)))
    }
}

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
fn result_panel(result: Option<&std::result::Result<Table, String>>) -> Html {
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
            Some(Err(e)) => div.notice.error { (e) },
        }
    }
}

/// An editable read-only SQL query that reruns on submit (`GET`, so the
/// query is in the URL and can be shared).
fn query_box(action: &str, hidden: &[(&str, &str)], query: &str, hint: &Html) -> Html {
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

/// Removed rows, then added rows (at most [`ROWS`] each), under one header.
fn row_diff_table(d: &ledge_rs_tables::RowDiff) -> Result<Html, ledge_rs_tables::Error> {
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

fn commit_rows(ui: &Ui, repo: &str, commits: &[(CommitId, Commit)]) -> Html {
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

/// When `path` last changed on `reference`.
enum LastChange {
    /// Changed by this commit.
    Commit(CommitId, Box<Commit>),
    /// The version at `reference` is not committed yet (staged on a branch).
    Uncommitted,
    /// Unchanged in the last `n` commits searched.
    Older(usize),
}

/// Whether two versions of a path (`None`: absent) are the same.
fn same(a: Option<&Entry>, b: Option<&Entry>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same_as(b),
        (None, None) => true,
        _ => false,
    }
}

/// The versions of one file in recent first-parent history.
struct Versions {
    /// The version at the ref is not committed yet (staged on a branch).
    uncommitted: bool,
    /// Commits that changed the file, newest first, with the entry each
    /// left (`None`: the commit deleted it).
    changes: Vec<(CommitId, Commit, Option<Entry>)>,
    /// Commits searched.
    searched: usize,
    /// The search reached the first commit, so `changes` is complete.
    complete: bool,
}

impl Versions {
    /// When the version at the ref was made.
    fn last(&self) -> LastChange {
        match self.changes.first() {
            _ if self.uncommitted => LastChange::Uncommitted,
            Some((id, c, _)) => LastChange::Commit(*id, Box::new(c.clone())),
            None => LastChange::Older(self.searched),
        }
    }
}

/// The commits among the last `depth` on `reference` (first parent) that
/// changed `path`: one `stat` per commit.
async fn file_versions(
    repo: &dyn Repo,
    reference: &str,
    path: &str,
    depth: usize,
) -> ledge_rs_core::Result<Versions> {
    let commits = repo.log(reference, depth).await?;
    let current = repo.stat(reference, path).await?;
    let mut states = Vec::with_capacity(commits.len());
    for (id, _) in &commits {
        states.push(repo.stat(&id.to_string(), path).await?);
    }
    let complete = commits.last().is_some_and(|(_, c)| c.parents.is_empty());
    let mut changes = Vec::new();
    for (i, (id, c)) in commits.iter().enumerate() {
        // The version before this commit; past the root there is nothing.
        let before = match states.get(i + 1) {
            Some(s) => s.as_ref(),
            None if complete => None,
            None => break,
        };
        if !same(states[i].as_ref(), before) {
            changes.push((*id, c.clone(), states[i].clone()));
        }
    }
    Ok(Versions {
        uncommitted: !same(current.as_ref(), states.first().and_then(Option::as_ref)),
        changes,
        searched: commits.len(),
        complete,
    })
}

/// When each file of a directory listing last changed on `reference`: one
/// `list_dir` per commit (at most [`LAST_CHANGE_DEPTH`]), not one history
/// walk per file. `files` must be the whole directory (one page). A file
/// missing from the result is older than the search.
async fn dir_last_changes(
    repo: &dyn Repo,
    reference: &str,
    prefix: &str,
    files: &[(String, Entry)],
) -> ledge_rs_core::Result<HashMap<String, LastChange>> {
    let mut out = HashMap::new();
    if files.is_empty() {
        return Ok(out);
    }
    let commits = repo.log(reference, LAST_CHANGE_DEPTH).await?;
    // Each file's version just after the commit being looked at.
    let mut newer: HashMap<&str, Option<Entry>> = files
        .iter()
        .map(|(p, e)| (p.as_str(), Some(e.clone())))
        .collect();
    let mut prev: Option<&(CommitId, Commit)> = None;
    let mut complete = false;
    for c in &commits {
        if out.len() == files.len() {
            break;
        }
        let l = repo
            .list_dir(&c.0.to_string(), prefix, None, DIR_PAGE)
            .await?;
        if l.next.is_some() {
            // The directory was bigger then: leave the rest unknown.
            complete = false;
            break;
        }
        let here: HashMap<&str, &Entry> = l.entries.iter().map(|(p, e)| (p.as_str(), e)).collect();
        for (p, _) in files {
            if out.contains_key(p) {
                continue;
            }
            let then = here.get(p.as_str()).copied();
            if !same(then, newer[p.as_str()].as_ref()) {
                out.insert(
                    p.clone(),
                    match prev {
                        Some((id, c)) => LastChange::Commit(*id, Box::new(c.clone())),
                        None => LastChange::Uncommitted,
                    },
                );
            }
            newer.insert(p.as_str(), then.cloned());
        }
        prev = Some(c);
        complete = c.1.parents.is_empty();
    }
    // History ended: the first commit made whatever is still unexplained.
    if complete && let Some((id, c)) = prev {
        for (p, _) in files {
            out.entry(p.clone())
                .or_insert_with(|| LastChange::Commit(*id, Box::new(c.clone())));
        }
    }
    Ok(out)
}

fn last_change_html(ui: &Ui, repo: &str, l: &LastChange) -> Html {
    match l {
        LastChange::Commit(id, c) => {
            let id = id.to_string();
            html! {
                "committed " b { (ago(c.time_ms)) } " in "
                a.sha href=(ui.commit_url(repo, &id)) { (short(&id)) }
                " " span.muted { (c.message) }
            }
        }
        LastChange::Uncommitted => html! { span.chip.changed { "uncommitted" } },
        LastChange::Older(n) => html! { span.muted { "unchanged in the last " (n) " commits" } },
    }
}

// ---- repositories ------------------------------------------------------------------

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

/// How far a branch's ancestry is searched against the default branch.
const RELATION_DEPTH: usize = 200;
/// Branches whose ahead/behind counts the Overview computes.
const RELATION_BRANCHES: usize = 50;
/// Commits listed under "Recent activity".
const RECENT: usize = 8;

/// How a branch relates to the default branch.
#[derive(Debug, PartialEq, Eq)]
enum Relation {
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
async fn relations(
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
                                    @if *dirty > 0 { " " span.chip.changed title="uncommitted changes" { (dirty) " uncommitted" } }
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

// ---- files -------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct RefPath {
    #[serde(rename = "ref")]
    reference: Option<String>,
    #[serde(default)]
    path: String,
}

/// `dir` as a directory prefix: `""` (the root) or ending in `/`.
fn as_dir(dir: &str) -> String {
    let dir = dir.trim_start_matches('/');
    if dir.is_empty() || dir.ends_with('/') {
        dir.to_owned()
    } else {
        format!("{dir}/")
    }
}

/// The directory a path is in (`""` or ending in `/`).
fn parent_dir(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..=i])
}

/// The directories from the root down to `dir`: `["", "a/", "a/b/"]`.
fn ancestors(dir: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut acc = String::new();
    for part in dir.split('/').filter(|p| !p.is_empty()) {
        acc.push_str(part);
        acc.push('/');
        out.push(acc.clone());
    }
    out
}

fn format_label(f: ledge_rs_tables::Format) -> &'static str {
    match f {
        ledge_rs_tables::Format::Csv => "CSV",
        ledge_rs_tables::Format::Tsv => "TSV",
        ledge_rs_tables::Format::Parquet => "Parquet",
        ledge_rs_tables::Format::Json => "JSON lines",
    }
}

fn file_icon(path: &str) -> &'static str {
    if sql::format_of(path).is_some() {
        "⊞"
    } else {
        "≡"
    }
}

/// The split view's navigation column: the tree from the root, opened down
/// to `dir`, with `selected` (a file, or a directory ending in `/`)
/// highlighted. One `list_dir` page per open level; `known` is `dir`'s
/// first page if the caller already has it.
async fn tree_nav(
    ui: &Ui,
    name: &str,
    repo: &dyn Repo,
    reference: &str,
    dir: &str,
    selected: &str,
    known: Option<&Listing>,
) -> ledge_rs_core::Result<Html> {
    let levels = ancestors(dir);
    let mut listings = Vec::with_capacity(levels.len());
    for level in &levels {
        listings.push(match known {
            Some(l) if level == dir => l.clone(),
            _ => repo.list_dir(reference, level, None, DIR_PAGE).await?,
        });
    }
    let nav = Tree {
        ui,
        name,
        reference,
        levels: &levels,
        listings: &listings,
        selected,
    };
    Ok(html! { nav.tree aria-label="Files" { (nav.level(0)) } })
}

struct Tree<'a> {
    ui: &'a Ui,
    name: &'a str,
    reference: &'a str,
    levels: &'a [String],
    listings: &'a [Listing],
    selected: &'a str,
}

impl Tree<'_> {
    fn level(&self, i: usize) -> Html {
        let (ui, name, r) = (self.ui, self.name, self.reference);
        let l = &self.listings[i];
        let at = self.levels[i].len();
        let depth = format!("d{}", i.min(8));
        html! {
            @for p in &l.prefixes {
                @if self.levels.get(i + 1) == Some(p) {
                    details open {
                        summary.item.(depth).on[p == self.selected] {
                            span.ic { "▾" }
                            a href=(ui.tree_url(name, r, p)) { (&p[at..]) }
                        }
                        (self.level(i + 1))
                    }
                } @else {
                    a.item.(depth) href=(ui.tree_url(name, r, p)) { span.ic { "▸" } (&p[at..]) }
                }
            }
            @for (path, _) in &l.entries {
                a.item.(depth).on[path == self.selected] href=(ui.blob_url(name, r, path)) title=(path) {
                    span.ic { (file_icon(path)) } (&path[at..])
                }
            }
            @if l.next.is_some() {
                a.item.more.(depth) href=(ui.tree_url(name, r, &self.levels[i])) { span.ic {} "more…" }
            }
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct TreeQuery {
    #[serde(rename = "ref")]
    reference: Option<String>,
    #[serde(default)]
    path: String,
    /// Continue the directory after this path (the previous page's last).
    after: Option<String>,
}

/// Files: the tree on the left, one directory on the right. Both read one
/// directory level at a time (`list_dir`), never the whole lake (AR-14).
pub(crate) async fn tree(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<TreeQuery>,
) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let prefix = as_dir(&q.path);
    let listing = r
        .list_dir(&reference, &prefix, q.after.as_deref(), DIR_PAGE)
        .await?;
    let whole = q.after.is_none() && listing.next.is_none();
    let changes = if whole {
        dir_last_changes(r.as_ref(), &reference, &prefix, &listing.entries).await?
    } else {
        HashMap::new()
    };
    let nav = tree_nav(
        &ui,
        &name,
        r.as_ref(),
        &reference,
        &prefix,
        &prefix,
        q.after.is_none().then_some(&listing),
    )
    .await?;
    let crumbs = path_crumbs(&ui, &name, &reference, &prefix);
    let up = parent_dir(prefix.trim_end_matches('/'));
    let body = html! {
        div.split {
            aside.side.panel { (nav) }
            div {
                div.headline {
                    (crumbs_html(&crumbs))
                    span.meta {
                        b { (listing.prefixes.len()) } " folders · " b { (listing.entries.len()) } " files"
                        @if listing.next.is_some() || q.after.is_some() { " on this page" }
                    }
                }
                div.panel {
                    @if listing.prefixes.is_empty() && listing.entries.is_empty() {
                        div.empty { "Nothing here yet." }
                    } @else {
                        table.grid {
                            thead { tr { th { "Name" } th.num { "Size" } th.x { "Last commit" } th { "When" } th {} } }
                            tbody {
                                @if !prefix.is_empty() {
                                    tr { td.mono { a href=(ui.tree_url(&name, &reference, up)) { span.icon { "↰" } ".." } } td {} td.x {} td {} td {} }
                                }
                                @for d in &listing.prefixes {
                                    tr { td.mono { a href=(ui.tree_url(&name, &reference, d)) { span.icon { "▸" } (&d[prefix.len()..]) } } td {} td.x {} td {} td {} }
                                }
                                @for (path, e) in &listing.entries {
                                    tr {
                                        td.mono.name title=(path) { a href=(ui.blob_url(&name, &reference, path)) { span.icon { (file_icon(path)) } (&path[prefix.len()..]) } }
                                        td.num { (size(e.size)) }
                                        @match changes.get(path) {
                                            Some(LastChange::Commit(id, c)) => {
                                                @let id = id.to_string();
                                                td.x title=(c.message) { a.sha href=(ui.commit_url(&name, &id)) { (short(&id)) } " " span.muted { (c.message) } }
                                                td.mono.muted { (ago(c.time_ms)) }
                                            },
                                            Some(LastChange::Uncommitted) => { td.x { span.chip.changed { "uncommitted" } } td.mono.muted { (ago(e.mtime_ms)) } },
                                            _ => { td.x.muted { @if whole { "older than " (LAST_CHANGE_DEPTH) " commits" } } td.mono.muted title="written" { (ago(e.mtime_ms)) } },
                                        }
                                        td { a.btn href=(ui.history_url(&name, &reference, path, None)) title="Versions of this file" { "History" } }
                                    }
                                }
                            }
                        }
                    }
                }
                @if let Some(next) = &listing.next {
                    a.btn href={ (ui.tree_url(&name, &reference, &prefix)) "&after=" (enc(next)) } { "Next page →" }
                }
            }
        }
    };
    Ok(Page::new(&ui, &who, Nav::Files, format!("{name}: files"))
        .in_repo(&name, Some(&reference))
        .here(format!("/tree?path={}", enc(&q.path)))
        .render(&body)
        .await)
}

/// A file that can't be queried: its text (`bytes` may be only the start of
/// a `total`-byte file), or a note for binary files.
fn preview(bytes: &Bytes, total: u64) -> Html {
    let partial = (bytes.len() as u64) < total;
    let text = if partial {
        diff::as_text_prefix(bytes)
    } else {
        diff::as_text(bytes)
    };
    let Some(t) = text else {
        return html! { div.empty { "Binary file (" (size(total)) "). Use Download." } };
    };
    html! {
        pre.file { (t) }
        @if partial {
            div.empty { "Showing the first " (size(bytes.len() as u64)) " of " (size(total)) ". Use Download for the rest." }
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct BlobQuery {
    #[serde(rename = "ref")]
    reference: Option<String>,
    #[serde(default)]
    path: String,
    /// The query on a tabular file (default: its first rows).
    q: Option<String>,
}

/// The file view. A tabular file opens as an editable query whose result is
/// the preview (design 0003, "the query lives in the file view"); other
/// files show their text.
pub(crate) async fn blob(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<BlobQuery>,
) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let path = q.path;
    let entry = r
        .stat(&reference, &path)
        .await?
        .ok_or_else(|| Error::NotFound(format!("{reference}:{path}")))?;
    let format = sql::format_of(&path);
    let user_q = q.q.filter(|s| !s.trim().is_empty());
    let versions = file_versions(r.as_ref(), &reference, &path, LAST_CHANGE_DEPTH).await?;
    let nav = tree_nav(
        &ui,
        &name,
        r.as_ref(),
        &reference,
        parent_dir(&path),
        &path,
        None,
    )
    .await?;
    let content = if cfg!(feature = "sql") && format.is_some() {
        let query = user_q.clone().unwrap_or_else(|| sql::default_query(&path));
        let result = file_query(r.as_ref(), &reference, &path, &entry, &query).await;
        let hint = html! {
            "Read-only SQL. " code { (sql::table_name(&path)) } " is this file; other tables at "
            b.mono { (reference) } " work too. "
            a href=(ui.sql_url(&name, &reference, &query)) { "SQL Studio →" }
        };
        html! {
            (query_box(&ui.repo_url(&name, "/blob"), &[("ref", &reference), ("path", &path)], &query, &hint))
            (result_panel(result.as_ref()))
        }
    } else {
        // Only the start of a large file is read (#282).
        let bytes = if entry.size > PREVIEW_BYTES {
            let start = ledge_rs_core::ByteRange::Bounded {
                start: 0,
                end: PREVIEW_BYTES,
            };
            r.get_range(&reference, &path, start).await?
        } else {
            r.get(&reference, &path).await?
        };
        html! { div.panel { (preview(&bytes.unwrap_or_default(), entry.size)) } }
    };
    let crumbs = path_crumbs(&ui, &name, &reference, &path);
    let uq = user_q.as_deref();
    let body = html! {
        div.split {
            aside.side.panel { (nav) }
            div {
                div.headline {
                    (crumbs_html(&crumbs))
                    div.actions {
                        a.btn href=(ui.history_url(&name, &reference, &path, uq)) { "History" }
                        a.btn href=(ui.repo_url(&name, &format!("/raw?ref={}&path={}", enc(&reference), enc(&path)))) { "Download" }
                    }
                }
                div.panel.strip {
                    span { b { (size(entry.size)) } @if let Some(f) = format { " " (format_label(f)) } @else if let Some(ct) = &entry.content_type { " " (ct) } }
                    span { (last_change_html(&ui, &name, &versions.last())) }
                    span.mono.faint title=(entry.checksum) { "checksum " (short(&entry.checksum)) }
                    span.muted { "written " (ago(entry.mtime_ms)) }
                }
                @if !entry.metadata.is_empty() {
                    div.panel { div.head { span.title { "Metadata" } } table.grid { tbody {
                        @for (k, v) in &entry.metadata { tr { td.mono { (k) } td.mono.x { (v) } } }
                    } } }
                }
                div.split.r {
                    div.main { (content) }
                    aside { (versions_panel(&ui, &name, &reference, &path, &versions, uq)) }
                }
            }
        }
    };
    let here = match uq {
        Some(q) => format!("/blob?path={}&q={}", enc(&path), enc(q)),
        None => format!("/blob?path={}", enc(&path)),
    };
    Ok(Page::new(&ui, &who, Nav::Files, path.clone())
        .in_repo(&name, Some(&reference))
        .here(here)
        .render(&body)
        .await)
}

/// The Versions column of the file view: each recent commit that changed
/// the file, linked to the file at that commit with the same query.
fn versions_panel(
    ui: &Ui,
    name: &str,
    reference: &str,
    path: &str,
    v: &Versions,
    q: Option<&str>,
) -> Html {
    html! {
        div.panel.versions {
            div.head {
                span.title { "Versions" } span { (v.changes.len()) @if !v.complete { "+" } }
                span.spacer {}
                a.muted href=(ui.history_url(name, reference, path, q)) { "history →" }
            }
            table.grid { tbody {
                @if v.uncommitted {
                    tr.on { td { span.chip.changed { "uncommitted" } } td.x.muted { "on " (reference) } td {} }
                }
                @for (i, (id, c, e)) in v.changes.iter().take(VERSION_ROWS).enumerate() {
                    @let id = id.to_string();
                    tr.on[i == 0 && !v.uncommitted] {
                        td { @if e.is_some() {
                            a.sha href=(ui.blob_q_url(name, &id, path, q)) title="This version" { (short(&id)) }
                        } @else { span.chip.removed { "deleted" } } }
                        td.x title=(c.message) { (c.message) }
                        td.mono.muted { (ago(c.time_ms)) }
                    }
                }
            } }
            @if v.changes.is_empty() && !v.uncommitted {
                div.empty { "Unchanged in the last " (v.searched) " commits." }
            }
        }
    }
}

/// Run `query` in the file view of `path`. The file's own table name always
/// means this file, so there is no catalog scan unless the query names
/// other tables; then the bounded scan of the SQL page is used.
#[cfg_attr(not(feature = "sql"), allow(clippy::unused_async))]
async fn file_query(
    repo: &dyn Repo,
    reference: &str,
    path: &str,
    entry: &Entry,
    query: &str,
) -> Option<std::result::Result<Table, String>> {
    #[cfg(feature = "sql")]
    {
        let own = (sql::table_name(path), path.to_owned(), entry.clone());
        let refs = match sql::referenced_tables(query) {
            Ok(r) => r,
            Err(e) => return Some(Err(e)),
        };
        let others = refs.iter().any(|t| t.name != own.0 && t.name != path);
        let (tables, truncated) = if others {
            let (mut all, truncated) =
                match discover_tables(repo, reference, MAX_SQL_TABLES, MAX_SQL_SCANNED).await {
                    Ok(t) => t,
                    Err(e) => return Some(Err(e.to_string())),
                };
            all.retain(|(t, p, _)| *t != own.0 || p == path);
            if !all.iter().any(|(_, p, _)| p == path) {
                all.push(own);
            }
            (all, truncated)
        } else {
            (vec![own], false)
        };
        run_sql(repo, reference, &tables, truncated, query).await.0
    }
    #[cfg(not(feature = "sql"))]
    {
        let _ = (repo, reference, path, entry, query);
        None
    }
}

#[derive(Deserialize)]
pub(crate) struct GotoQuery {
    #[serde(rename = "ref")]
    reference: Option<String>,
    /// What to find: a branch, tag, commit id (prefix), path or ref expression.
    #[serde(default)]
    q: String,
    /// The ref switcher's free-text form: the page to reload at `ref`.
    to: Option<String>,
}

/// The header's go-to box and free-text ref switcher: redirect to the best
/// match for `q` (branch, tag, commit, file, directory, ref expression), or
/// reload `to` at `ref`.
pub(crate) async fn goto(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(g): Query<GotoQuery>,
) -> UiResult<Response> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = g
        .reference
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| r.default_branch().to_owned(), |s| s.trim().to_owned());
    let go = |url: String| Ok(axum::response::Redirect::to(&url).into_response());
    let q = g.q.trim();
    if q.is_empty() {
        r.resolve(&reference).await?; // an unknown ref is an error page, not a broken view
        let to =
            g.to.filter(|t| t.starts_with('/') && !t.starts_with("//"))
                .unwrap_or_else(|| "/tree".into());
        let sep = if to.contains('?') { '&' } else { '?' };
        return go(ui.repo_url(&name, &format!("{to}{sep}ref={}", enc(&reference))));
    }
    let branches = r.branches().await?;
    let tags: Vec<String> = r.tags().await?.into_iter().map(|(n, _)| n).collect();
    let pick = |names: &[String]| {
        names
            .iter()
            .find(|n| *n == q)
            .or_else(|| names.iter().find(|n| n.starts_with(q)))
            .cloned()
    };
    if let Some(b) = branches
        .iter()
        .find(|n| *n == q)
        .cloned()
        .or_else(|| tags.iter().find(|n| *n == q).cloned())
    {
        return go(ui.tree_url(&name, &b, ""));
    }
    let path = q.trim_start_matches('/');
    if r.stat(&reference, path).await?.is_some() {
        return go(ui.blob_url(&name, &reference, path));
    }
    let dir = format!("{}/", path.trim_end_matches('/'));
    let l = r.list_dir(&reference, &dir, None, 1).await?;
    if !l.entries.is_empty() || !l.prefixes.is_empty() {
        return go(ui.tree_url(&name, &reference, &dir));
    }
    if let Some(b) = pick(&branches).or_else(|| pick(&tags)) {
        return go(ui.tree_url(&name, &b, ""));
    }
    if let Ok(id) = r.resolve(q).await {
        return if q.len() >= 4 && q.bytes().all(|b| b.is_ascii_hexdigit()) {
            go(ui.commit_url(&name, &id.to_string()))
        } else {
            go(ui.log_url(&name, q))
        };
    }
    Err(Error::NotFound(format!("nothing named {q:?} at {reference}")).into())
}

/// Raw bytes, always as a download (never rendered by the browser). The
/// body is streamed from storage, so memory use does not grow with the file.
pub(crate) async fn raw(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<RefPath>,
) -> UiResult<Response> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let (entry, stream) = r
        .read_stream(&reference, &q.path)
        .await?
        .ok_or_else(|| Error::NotFound(format!("{reference}:{}", q.path)))?;
    let file = q.path.rsplit('/').next().unwrap_or("download");
    let file: String = file
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{file}\""),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (header::CONTENT_LENGTH, entry.size.to_string()),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

// ---- history -----------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct LogQuery {
    #[serde(rename = "ref")]
    reference: Option<String>,
    limit: Option<usize>,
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

// ---- compare ------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct CompareQuery {
    base: Option<String>,
    head: Option<String>,
    /// The header's ref switcher: the same as `head`.
    #[serde(rename = "ref")]
    reference: Option<String>,
    /// A file whose diff starts open (e.g. from a file's history).
    file: Option<String>,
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
    let changes = r.diff(&base, &head).await?;
    let ahead = r.log(&head, 50).await?;
    let base_ids: BTreeSet<_> = r
        .log(&base, 500)
        .await?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let new_commits: Vec<_> = ahead
        .into_iter()
        .take_while(|(id, _)| !base_ids.contains(id))
        .collect();
    let diffs = render_changes(
        &ui,
        &name,
        r.as_ref(),
        Some(&base),
        &head,
        &changes,
        q.file.as_deref(),
    )
    .await?;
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
                button.primary type="submit" { "Compare" }
            }
            span.meta {
                b { (new_commits.len()) @if new_commits.len() == 50 { "+" } }
                @if new_commits.len() == 1 { " commit · " } @else { " commits · " }
                b { (changes.len()) } " files · "
                span.plus { "+" (diffs.plus) } " " span.minus { "−" (diffs.minus) } " rows/lines"
            }
            div.actions {
                a.btn href=(ui.compare_url(&name, &head, &base)) title="Compare the other way" { "Swap" }
            }
        }
        @if !new_commits.is_empty() {
            details.panel.commits {
                summary.strip {
                    b { (new_commits.len()) @if new_commits.len() == 1 { " commit" } @else { " commits" } }
                    @for (id, c) in new_commits.iter().take(3) {
                        @let id = id.to_string();
                        span { a.sha href=(ui.commit_url(&name, &id)) { (short(&id)) } " " (c.message) }
                    }
                    span.faint { "▾ all" }
                }
                (commit_rows(&ui, &name, &new_commits))
            }
        }
        (diffs.html)
    };
    let tags: Vec<String> = r.tags().await?.into_iter().map(|(t, _)| t).collect();
    Ok(
        Page::new(&ui, &who, Nav::Compare, format!("{name}: {base}...{head}"))
            .in_repo(&name, Some(&head))
            .with_refs(&branches, &tags)
            .here(format!("/compare?base={}", enc(&base)))
            .render(&body)
            .await,
    )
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
struct Diffs {
    html: Html,
    plus: usize,
    minus: usize,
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
async fn render_changes(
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
    if let Plan::Table(f) = plan {
        let old_side = sides.0.then(|| old.clone());
        let new_side = sides.1.then(|| new.clone());
        // Not comparable as tables (e.g. changed columns): fall back to text.
        if let Ok(d) = ledge_rs_tables::diff_bytes(path, f, old_side, new_side)
            && let Ok(m) = row_diff_table(&d)
        {
            return DiffOut {
                html: m,
                stats: (d.added.num_rows(), d.removed.num_rows()),
                rows: true,
                lines: 0,
            };
        }
    }
    match (diff::as_text(old), diff::as_text(new)) {
        (Some(o), Some(n)) => {
            let u = diff::unified(o, n, deadline, max_lines);
            DiffOut {
                html: u.html,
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

// ---- SQL ---------------------------------------------------------------------------

/// Maximum tabular files listed in the `/sql` catalog table before truncating.
const MAX_SQL_TABLES: usize = 500;
/// Maximum total files and directories visited while building the `/sql` catalog.
const MAX_SQL_SCANNED: usize = 2_000;

/// Bounded tree walk via `list_dir` so opening `/sql` on a million-file lake
/// scans at most [`MAX_SQL_SCANNED`] items instead of every leaf in the tree.
async fn discover_tables(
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
    reference: Option<String>,
    #[serde(default)]
    q: String,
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
        run_sql(r.as_ref(), &reference, &tables, catalog_truncated, &query).await;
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

/// Run `query`, loading only the tables referenced in its SQL AST, and return
/// `(result, loaded_file_paths)`. `None` result if `query` is blank.
#[cfg_attr(not(feature = "sql"), allow(clippy::unused_async))]
#[allow(clippy::too_many_lines)] // one resolution step per table reference
async fn run_sql(
    repo: &dyn Repo,
    reference: &str,
    tables: &[(String, String, Entry)],
    catalog_truncated: bool,
    query: &str,
) -> (Option<std::result::Result<Table, String>>, Vec<String>) {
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
        let mut total = 0u64;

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
                    Err(e) => return (Some(Err(e.to_string())), Vec::new()),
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
                                Some(Err(format!(
                                    "table '{}' was not found in the first {} discovered tables; quote its exact file path instead (e.g. SELECT * FROM \"dir/file.parquet\")",
                                    tr.name,
                                    tables.len()
                                ))),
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
                            Some(Err(format!(
                                "ambiguous table name '{}': matches multiple files ({}); query the exact file path in double quotes, e.g. SELECT * FROM {}",
                                tr.name,
                                files.join(", "),
                                sql::quoted_ident(&many[0].1)
                            ))),
                            Vec::new(),
                        );
                    }
                }
            };

            if !registered.insert(reg_name.clone()) {
                continue;
            }
            total += entry.size;
            if total > sql::MAX_INPUT {
                return (
                    Some(Err(format!(
                        "the tables in this query are over {} in total, the most the UI reads \
                         for one query; query larger files from Python (ledgers, or ledge:// \
                         paths with DuckDB or Polars)",
                        size(sql::MAX_INPUT)
                    ))),
                    Vec::new(),
                );
            }
            let Some(fmt) = sql::format_of(&path) else {
                continue;
            };
            let bytes = match repo.get(reference, &path).await {
                Ok(Some(b)) => b,
                Ok(None) => continue,
                Err(e) => return (Some(Err(e.to_string())), Vec::new()),
            };
            loaded_paths.push(path);
            inputs.push((reg_name, fmt, bytes));
        }

        let result = sql::query(inputs, query, RESULT_ROWS).await;
        (Some(result), loaded_paths)
    }
    #[cfg(not(feature = "sql"))]
    {
        let _ = (repo, reference, tables, catalog_truncated);
        (
            Some(Err("this build has no SQL engine (feature `sql`)".into())),
            Vec::new(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(enc("a b/c&d"), "a%20b/c%26d");
        assert!(glob("main", "main"));
        assert!(glob("release-*", "release-1"));
        assert!(!glob("release-?", "release-10"));
        assert_eq!(size(2048), "2.0 KiB");
    }

    /// #146: `/raw` used to buffer the whole object in memory (`Repo::get`),
    /// so downloading a multi-GB file could OOM the server. The body must be
    /// a stream (no exact size known up front) with the right length header.
    #[tokio::test]
    async fn raw_download_streams_instead_of_buffering() {
        use axum::body::HttpBody as _;
        use ledge_rs_core::Catalog;
        use object_store::memory::InMemory;
        use tower::ServiceExt as _;

        let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
        let catalog = Catalog::new(store, "repos");
        let repo = catalog.create("lake", "main").await.unwrap();
        repo.set_protected_branches(vec![]).await.unwrap();
        let big = Bytes::from(vec![7u8; 9 << 20]); // above the 8 MiB single-PUT limit
        repo.put("main", "big.bin", big.clone()).await.unwrap();

        let app = crate::router(Arc::new(catalog), "/ui");
        let resp = app
            .oneshot(
                axum::http::Request::get("/r/lake/raw?ref=main&path=big.bin")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()[header::CONTENT_LENGTH],
            big.len().to_string().as_str()
        );
        assert_eq!(resp.body().size_hint().exact(), None, "body was buffered");
        let got = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(got, big);
    }

    async fn demo() -> axum::Router {
        use ledge_rs_core::Catalog;
        use object_store::memory::InMemory;
        let catalog = Catalog::new(Arc::new(InMemory::new()), "");
        let repo = catalog.create("lake", "main").await.unwrap();
        repo.set_protected_branches(vec![]).await.unwrap();
        repo.put("main", "marts/daily/orders.csv", Bytes::from("a\n1\n"))
            .await
            .unwrap();
        repo.commit("main", "load", std::collections::BTreeMap::new())
            .await
            .unwrap();
        repo.create_branch("run-1", "main").await.unwrap();
        repo.create_tag("v1", "main").await.unwrap();
        repo.create_branch("run-2", "main").await.unwrap();
        repo.put("run-2", "marts/daily/orders.csv", Bytes::from("a\n2\n"))
            .await
            .unwrap();
        repo.commit("run-2", "run 2", std::collections::BTreeMap::new())
            .await
            .unwrap();
        crate::router(Arc::new(catalog), "/ui")
    }

    async fn get(app: &axum::Router, uri: &str) -> (u16, String, String) {
        use tower::ServiceExt as _;
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get(uri)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get(header::LOCATION)
            .map_or_else(String::new, |v| v.to_str().unwrap().to_owned());
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            location,
            String::from_utf8_lossy(&body).into_owned(),
        )
    }

    /// Layout v1 (#97): one app bar with repository and ref switchers, tabs
    /// (with SQL Studio), path crumbs, and the ref carried by the tabs.
    #[tokio::test]
    async fn frame_has_switchers_tabs_and_path() {
        let app = demo().await;
        let (status, _, html) =
            get(&app, "/r/lake/blob?ref=run-1&path=marts/daily/orders.csv").await;
        assert_eq!(status, 200);
        assert!(html.contains("class=\"appbar\""));
        assert!(!html.contains("sidebar"));
        for tab in ["Overview", "Files", "Commits", "Compare", "SQL Studio"] {
            assert!(html.contains(&format!(">{tab}</a>")), "{tab}");
        }
        // the ref switcher lists branches and tags, and reloads this file at each
        assert!(html.contains("/ui/r/lake/blob?path=marts/daily/orders.csv&amp;ref=main"));
        assert!(html.contains("/ui/r/lake/blob?path=marts/daily/orders.csv&amp;ref=v1"));
        // tabs keep the ref; path crumbs link each directory
        assert!(html.contains("/ui/r/lake/log?ref=run-1"));
        assert!(html.contains("/ui/r/lake/tree?ref=run-1&amp;path=marts/daily/"));
        // reading pages are capped, data pages are wide
        assert!(html.contains("class=\"page wide\""));
        let (_, _, html) = get(&app, "/r/lake/log?ref=main").await;
        assert!(html.contains("class=\"page read\""));
    }

    /// #97 PR 2: the Files page is a split view (tree + directory), and each
    /// file shows the commit that last changed it.
    #[tokio::test]
    async fn files_page_has_tree_and_last_commits() {
        let app = demo().await;
        let (status, _, html) = get(&app, "/r/lake/tree?ref=run-1&path=marts/daily/").await;
        assert_eq!(status, 200);
        // the tree is open down to the directory, which is highlighted
        assert!(html.contains("<nav class=\"tree\""));
        assert!(html.contains("<details open>"));
        assert!(html.contains("class=\"item d1 on\""));
        // a tabular file opens the file view (no longer the SQL console)
        assert!(html.contains("/ui/r/lake/blob?ref=run-1&amp;path=marts/daily/orders.csv"));
        assert!(!html.contains("/sql?ref=run-1&amp;q="));
        // the commit that last changed it
        assert!(html.contains("load</span>"), "{html}");
    }

    /// #97 PR 2: a tabular file opens as an editable query whose result is
    /// the preview; the query is kept across versions, refs and history.
    #[cfg(feature = "sql")]
    #[tokio::test]
    async fn file_view_is_a_query_kept_across_versions() {
        let app = demo().await;
        let (status, _, html) =
            get(&app, "/r/lake/blob?ref=main&path=marts/daily/orders.csv").await;
        assert_eq!(status, 200);
        assert!(html.contains("SELECT * FROM marts_daily_orders LIMIT 20</textarea>"));
        assert!(
            html.contains("a <span class=\"ty\">i64</span>"),
            "typed header"
        );
        assert!(
            html.contains("<td class=\"num\">1</td>"),
            "the row, right-aligned"
        );
        // a custom query reruns on the page
        let q = enc("SELECT a * 10 AS ten FROM marts_daily_orders");
        let (_, _, html) = get(
            &app,
            &format!("/r/lake/blob?ref=main&path=marts/daily/orders.csv&q={q}"),
        )
        .await;
        assert!(html.contains("<td class=\"num\">10</td>"), "{html}");
        // ... and is kept by the ref switcher, the versions and history
        assert!(html.contains(&format!(
            "/blob?path=marts/daily/orders.csv&amp;q={q}&amp;ref=v1"
        )));
        assert!(html.contains(&format!(
            "path=marts/daily/orders.csv&amp;q={q}\" title=\"This version\""
        )));
        assert!(html.contains(&format!(
            "/history?ref=main&amp;path=marts/daily/orders.csv&amp;q={q}"
        )));
        // other tables at the ref work too, and errors show on the page
        let q = enc("SELECT count(*) AS n FROM nope");
        let (status, _, html) = get(
            &app,
            &format!("/r/lake/blob?ref=main&path=marts/daily/orders.csv&q={q}"),
        )
        .await;
        assert_eq!(status, 200);
        assert!(html.contains("class=\"notice error\""), "{html}");
    }

    /// #97 PR 4: SQL Studio is a split view. Every table at the ref is
    /// listed with its columns; the tables the query reads start open.
    #[cfg(feature = "sql")]
    #[tokio::test]
    async fn sql_studio_lists_tables_with_columns() {
        let app = demo().await;
        let q = enc("SELECT count(*) AS n FROM marts_daily_orders");
        let (status, _, html) = get(&app, &format!("/r/lake/sql?ref=main&q={q}")).await;
        assert_eq!(status, 200);
        assert!(html.contains("<nav class=\"tree catalog\""));
        assert!(
            html.contains(
                "<details open><summary class=\"item\" title=\"marts/daily/orders.csv\">"
            ),
            "{html}"
        );
        assert!(html.contains("<span class=\"col\">a <span class=\"ty\">i64</span></span>"));
        assert!(html.contains("<td class=\"num\">1</td>"), "the count");
        // the ref is part of the query form; the file read is listed with its last commit
        assert!(html.contains("name=\"ref\" list=\"refs\" value=\"main\""));
        assert!(html.contains("Files in this query"));
        // a blank query starts on the first table
        let (_, _, html) = get(&app, "/r/lake/sql?ref=main").await;
        assert!(html.contains("SELECT * FROM marts_daily_orders LIMIT 20</textarea>"));
    }

    /// #97 PR 3: Compare is a split view: the changed files as a tree, and
    /// one collapsible diff per file; commits fold into one line.
    #[tokio::test]
    async fn compare_is_a_split_view_with_collapsible_diffs() {
        let app = demo().await;
        let (status, _, html) = get(&app, "/r/lake/compare?base=v1&head=main").await;
        assert_eq!(status, 200);
        assert!(html.contains("No changes."));
        // run-1 changes the table; the diff is open, the commit folds
        let (status, _, html) = get(&app, "/r/lake/compare?base=main&head=run-2").await;
        assert_eq!(status, 200);
        assert!(html.contains("<nav class=\"tree changes\""), "{html}");
        assert!(html.contains("href=\"#marts/daily/orders.csv\""));
        assert!(html.contains("<span class=\"chip plain letter changed\">M</span>"));
        assert!(html.contains("<details class=\"file\" id=\"marts/daily/orders.csv\" open>"));
        assert!(html.contains("rows (multiset)"));
        assert!(html.contains("<details class=\"panel commits\">"));
        assert!(html.contains("/compare?base=run-2&amp;head=main"), "swap");
    }

    /// Lines from a small alphabet in random order: Myers' worst case, where
    /// an unbounded line diff takes seconds (#282).
    fn churn(lines: usize, seed: u64) -> String {
        let mut x = seed;
        (0..lines).fold(String::new(), |mut s, _| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let _ = writeln!(s, "{}", x % 4);
            s
        })
    }

    /// A CSV of about `bytes` bytes.
    fn big_csv(bytes: usize, offset: usize) -> Bytes {
        let mut s = String::from("n\n");
        let mut i = offset;
        while s.len() < bytes {
            let _ = writeln!(s, "{i:09}");
            i += 1;
        }
        Bytes::from(s)
    }

    /// #282: diffs and queries in the UI are bounded. A rewritten text file
    /// is diffed once, within a deadline, and only part of it is rendered;
    /// tables over the UI's 32 MiB limit are neither diffed nor queried;
    /// a large text file previews its start without being read in full.
    #[tokio::test]
    async fn diffs_and_queries_are_bounded() {
        use ledge_rs_core::Catalog;
        use object_store::memory::InMemory;
        let catalog = Catalog::new(Arc::new(InMemory::new()), "");
        let repo = catalog.create("lake", "main").await.unwrap();
        repo.set_protected_branches(vec![]).await.unwrap();
        let meta = std::collections::BTreeMap::new;
        repo.put("main", "log.txt", Bytes::from(churn(200_000, 1)))
            .await
            .unwrap();
        repo.put("main", "big/a.csv", big_csv(17 << 20, 0))
            .await
            .unwrap();
        repo.commit("main", "v1", meta()).await.unwrap();
        repo.create_branch("dev", "main").await.unwrap();
        repo.put("dev", "log.txt", Bytes::from(churn(200_000, 2)))
            .await
            .unwrap();
        repo.put("dev", "big/a.csv", big_csv(17 << 20, 7))
            .await
            .unwrap();
        repo.put("dev", "big/b.csv", big_csv(17 << 20, 0))
            .await
            .unwrap();
        let mut text = churn(1_500_000, 3);
        text.insert_str(0, "first line\n");
        repo.put("dev", "notes.txt", Bytes::from(text))
            .await
            .unwrap();
        repo.commit("dev", "v2", meta()).await.unwrap();
        let app = crate::router(Arc::new(catalog), "/ui");

        let started = std::time::Instant::now();
        let (status, _, html) = get(&app, "/r/lake/compare?base=main&head=dev").await;
        assert_eq!(status, 200);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "{:?}",
            started.elapsed()
        );
        // the text diff is cut short, and the page stays small
        assert!(html.contains("Diff truncated"), "truncation note");
        assert!(html.len() < 2 << 20, "{} bytes of HTML", html.len());
        // a.csv: 34 MiB together, over the UI's limit, so not diffed
        assert!(html.contains("too large to diff in the UI"), "table limit");
        assert!(html.contains("ledge diff --rows"));
        // b.csv alone (17 MiB, added) is diffed as rows
        assert!(html.contains("rows (multiset)"));

        // a query over both tables (34 MiB) is refused, naming the limit
        let q = enc("SELECT count(*) FROM big_a JOIN big_b ON big_a.n = big_b.n");
        let (status, _, html) = get(&app, &format!("/r/lake/sql?ref=dev&q={q}")).await;
        assert_eq!(status, 200);
        if cfg!(feature = "sql") {
            assert!(html.contains("32.0 MiB"), "the limit in the error");
        }

        // a 3 MiB text file previews its first lines
        let (status, _, html) = get(&app, "/r/lake/blob?ref=dev&path=notes.txt").await;
        assert_eq!(status, 200);
        assert!(html.contains("first line"), "preview");
        assert!(html.contains("Showing the first"), "preview note");
    }

    /// #97 PR 5: the Overview shows how each branch relates to the default
    /// branch: up to date, merged, or ahead/behind (first-parent counts).
    #[tokio::test]
    async fn overview_shows_ahead_behind_and_merged() {
        use ledge_rs_core::{Catalog, MergeOptions};
        use object_store::memory::InMemory;
        let catalog = Catalog::new(Arc::new(InMemory::new()), "");
        let repo = catalog.create("lake", "main").await.unwrap();
        repo.set_protected_branches(vec![]).await.unwrap();
        let meta = std::collections::BTreeMap::new;
        repo.put("main", "a.txt", Bytes::from("1")).await.unwrap();
        repo.commit("main", "load", meta()).await.unwrap();
        repo.create_branch("stale", "main").await.unwrap();
        repo.create_branch("feature", "main").await.unwrap();
        repo.put("feature", "f.txt", Bytes::from("f"))
            .await
            .unwrap();
        repo.commit("feature", "feature work", meta())
            .await
            .unwrap();
        repo.create_branch("run", "main").await.unwrap();
        repo.put("run", "r.txt", Bytes::from("r")).await.unwrap();
        repo.commit("run", "run", meta()).await.unwrap();
        repo.merge("run", "main", &MergeOptions::default())
            .await
            .unwrap();
        repo.create_branch("fresh", "main").await.unwrap();

        let heads: Vec<(String, CommitId)> = {
            let mut out = Vec::new();
            for b in ["stale", "feature", "run", "fresh"] {
                out.push((b.to_owned(), repo.resolve(b).await.unwrap()));
            }
            out
        };
        let heads: Vec<(&str, CommitId)> = heads.iter().map(|(b, id)| (b.as_str(), *id)).collect();
        let rel = relations(&repo, "main", &heads).await.unwrap();
        assert_eq!(
            rel["stale"],
            Relation::Counts {
                ahead: 0,
                behind: 1
            }
        );
        assert_eq!(
            rel["feature"],
            Relation::Counts {
                ahead: 1,
                behind: 1
            }
        );
        assert_eq!(rel["run"], Relation::Merged);
        assert_eq!(rel["fresh"], Relation::Same);

        let app = crate::router(Arc::new(catalog), "/ui");
        let (status, _, html) = get(&app, "/r/lake").await;
        assert_eq!(status, 200);
        assert!(html.contains("title=\"1 ahead, 1 behind\""), "{html}");
        assert!(html.contains(">merged</span>"));
        assert!(html.contains("up to date"));
        assert!(html.contains("Recent activity on main"));
    }

    /// The versions walk: uncommitted changes, edits and the first commit.
    #[tokio::test]
    async fn versions_and_directory_last_changes() {
        use ledge_rs_core::Catalog;
        use object_store::memory::InMemory;
        let catalog = Catalog::new(Arc::new(InMemory::new()), "");
        let repo = catalog.create("lake", "main").await.unwrap();
        repo.set_protected_branches(vec![]).await.unwrap();
        let commit = |m: &'static str| {
            let repo = repo.clone();
            async move {
                repo.commit("main", m, std::collections::BTreeMap::new())
                    .await
                    .unwrap()
            }
        };
        repo.put("main", "d/a.txt", Bytes::from("1")).await.unwrap();
        repo.put("main", "d/b.txt", Bytes::from("1")).await.unwrap();
        let first = commit("first").await;
        repo.put("main", "d/a.txt", Bytes::from("2")).await.unwrap();
        let second = commit("second").await;
        repo.put("main", "other.txt", Bytes::from("x"))
            .await
            .unwrap();
        commit("unrelated").await;
        repo.put("main", "d/b.txt", Bytes::from("staged"))
            .await
            .unwrap();

        let v = file_versions(&repo, "main", "d/a.txt", 50).await.unwrap();
        assert!(!v.uncommitted && v.complete);
        let ids: Vec<CommitId> = v.changes.iter().map(|(id, ..)| *id).collect();
        assert_eq!(ids, [second, first]);
        let v = file_versions(&repo, "main", "d/b.txt", 50).await.unwrap();
        assert!(v.uncommitted);
        assert!(matches!(v.last(), LastChange::Uncommitted));

        let files = repo.list_dir("main", "d/", None, 10).await.unwrap().entries;
        let last = dir_last_changes(&repo, "main", "d/", &files).await.unwrap();
        assert!(matches!(&last["d/a.txt"], LastChange::Commit(id, _) if *id == second));
        assert!(matches!(&last["d/b.txt"], LastChange::Uncommitted));
        // at the commit before the staged change, b.txt dates from the first commit
        let head = repo.resolve("main").await.unwrap().to_string();
        let files = repo.list_dir(&head, "d/", None, 10).await.unwrap().entries;
        let last = dir_last_changes(&repo, &head, "d/", &files).await.unwrap();
        assert!(matches!(&last["d/b.txt"], LastChange::Commit(id, _) if *id == first));
    }

    /// The brand (#71): the app bar and the tab show the isotype, served as
    /// a file; it is the same as the docs site's.
    #[tokio::test]
    async fn brand_logo_and_favicon() {
        use tower::ServiceExt as _;
        let app = demo().await;
        let (_, _, html) = get(&app, "/r/lake").await;
        assert!(
            html.contains(r#"<img src="/ui/isotype.svg" alt="""#),
            "{html}"
        );
        assert!(html.contains(r#"<link rel="icon" type="image/svg+xml" href="/ui/isotype.svg">"#));
        for (route, file) in [("/isotype.svg", "docs/assets/brand/isotype.svg")] {
            let resp = app
                .clone()
                .oneshot(
                    axum::http::Request::get(route)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/svg+xml");
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            // In the repository (not in a packaged crate, which has no docs/),
            // the copies match the docs site's brand assets.
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            if root.join("docs/assets/brand").is_dir() {
                let want = std::fs::read(root.join(file)).unwrap();
                assert_eq!(
                    body.as_ref(),
                    want.as_slice(),
                    "{route} differs from {file}"
                );
            }
        }
    }

    #[tokio::test]
    async fn goto_finds_files_dirs_refs_and_commits() {
        let app = demo().await;
        let go = |q: &str| format!("/r/lake/goto?ref=main&q={}", enc(q));
        let (s, l, _) = get(&app, &go("marts/daily/orders.csv")).await;
        assert_eq!(
            (s, l.as_str()),
            (303, "/ui/r/lake/blob?ref=main&path=marts/daily/orders.csv")
        );
        let (_, l, _) = get(&app, &go("marts")).await;
        assert_eq!(l, "/ui/r/lake/tree?ref=main&path=marts/");
        let (_, l, _) = get(&app, &go("run")).await;
        assert_eq!(l, "/ui/r/lake/tree?ref=run-1&path=");
        let (_, l, _) = get(&app, &go("v1")).await;
        assert_eq!(l, "/ui/r/lake/tree?ref=v1&path=");
        let (_, l, _) = get(&app, &go("main~1")).await;
        assert_eq!(l, "/ui/r/lake/log?ref=main~1");
        let (s, _, _) = get(&app, &go("nothing-like-this")).await;
        assert_eq!(s, 404);
        // the ref switcher's free-text form
        let (_, l, _) = get(&app, "/r/lake/goto?ref=v1&to=/log").await;
        assert_eq!(l, "/ui/r/lake/log?ref=v1");
        let (_, l, _) = get(&app, "/r/lake/goto?ref=v1&to=//evil.example").await;
        assert_eq!(l, "/ui/r/lake/tree?ref=v1");
        let (s, _, _) = get(&app, "/r/lake/goto?ref=nope&to=/log").await;
        assert_eq!(s, 404);
    }

    /// AR-14 (#97): the Files page lists one directory level (`list_dir`).
    /// It used to call the recursive `Repo::list`, which reads every leaf
    /// of the tree under the prefix: at the root, the whole lake.
    #[tokio::test]
    async fn files_page_reads_one_directory_level_not_the_whole_lake() {
        use ledge_rs_core::Catalog;
        use object_store::memory::InMemory;

        let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
        let writer = Catalog::new(store.clone(), "");
        let repo = writer.create("lake", "main").await.unwrap();
        repo.set_protected_branches(vec![]).await.unwrap();
        for i in 0..10_000 {
            repo.put(
                "main",
                &format!("big/part-{i:05}.csv"),
                Bytes::from("a\n1\n"),
            )
            .await
            .unwrap();
        }
        repo.put("main", "readme.txt", Bytes::from("hi"))
            .await
            .unwrap();
        repo.commit("main", "load", std::collections::BTreeMap::new())
            .await
            .unwrap();

        // A second catalog over the same bucket: its node cache is cold.
        let reader = Catalog::new(store, "");
        let handle = reader.get("lake").await.unwrap();
        let app = crate::router(Arc::new(reader), "/ui");
        let before = handle.store().stats();
        let (status, _, html) = get(&app, "/r/lake/tree?ref=main&path=").await;
        let read = handle.store().stats() - before;
        assert_eq!(status, 200);
        assert!(html.contains("big/") && html.contains("readme.txt"));
        assert!(
            !html.contains("part-00001.csv"),
            "listed below the directory"
        );
        // The whole tree is about 1.3 MB of leaves; one level is a few of them.
        assert!(
            read.bytes_read < 250_000,
            "the Files page read {} bytes in {} requests",
            read.bytes_read,
            read.gets
        );
    }

    #[cfg(feature = "sql")]
    #[tokio::test]
    async fn sql_loads_only_ast_referenced_tables_and_handles_collisions() {
        use ledge_rs_core::{RepoOptions, Repository, TreeConfig};
        use object_store::memory::InMemory;
        use std::collections::BTreeMap;

        let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
        let repo = Repository::create(
            store,
            "",
            "main",
            TreeConfig::default(),
            RepoOptions::default(),
        )
        .await
        .unwrap();
        repo.set_protected_branches(vec![]).await.unwrap();

        // Populate trap tables whose names appear inside SQL syntax (`t`, `select`, `orders`)
        // plus two colliding paths (`a/b_c.csv` and `a_b/c.csv` -> `a_b_c`).
        for (path, body) in [
            ("t.csv", "v\n999\n"),
            ("select.csv", "v\n888\n"),
            ("orders.csv", "v\n777\n"),
            ("orders_2025.csv", "v\n42\n"),
            ("a/b_c.csv", "src\nslash\n"),
            ("a_b/c.csv", "src\nunderscore\n"),
        ] {
            repo.put("main", path, Bytes::from(body)).await.unwrap();
        }
        let head = repo
            .commit("main", "seed", BTreeMap::new())
            .await
            .unwrap()
            .to_string();

        let (tables, truncated) = discover_tables(&repo, &head, 100, 100).await.unwrap();
        assert!(!truncated);
        assert_eq!(tables.len(), 6);

        // 1. Only `orders_2025.csv` is fetched (1 data GET = 5 bytes), never `t.csv`, `select.csv`, or `orders.csv`.
        let before = repo.store().stats();
        let (res, loaded) = run_sql(
            &repo,
            &head,
            &tables,
            false,
            "SELECT v FROM orders_2025 LIMIT 20",
        )
        .await;
        let after = repo.store().stats();
        assert_eq!(res.unwrap().unwrap().rows, [[Some("42".into())]]);
        assert_eq!(loaded, vec!["orders_2025.csv"]);
        assert_eq!(
            (after - before).bytes_read,
            "v\n42\n".len() as u64,
            "unexpected extra file bytes read"
        );

        // 2. CTE alias `t` does NOT trigger loading `t.csv`.
        let before = repo.store().stats();
        let (res, loaded) = run_sql(
            &repo,
            "main",
            &tables,
            false,
            "WITH t AS (SELECT 7 AS x) SELECT x FROM t",
        )
        .await;
        assert_eq!(res.unwrap().unwrap().rows, [[Some("7".into())]]);
        assert_eq!(loaded, Vec::<String>::new());
        assert_eq!((repo.store().stats() - before).bytes_read, 0);

        // 3. Unquoted collided name `a_b_c` errors explicitly; quoted exact path succeeds.
        let (err_res, _) = run_sql(&repo, "main", &tables, false, "SELECT src FROM a_b_c").await;
        let msg = err_res.unwrap().unwrap_err();
        assert!(
            msg.contains("ambiguous table name 'a_b_c'")
                && msg.contains("'a/b_c.csv'")
                && msg.contains("'a_b/c.csv'"),
            "{msg}"
        );

        let (ok_res, loaded) = run_sql(
            &repo,
            "main",
            &tables,
            false,
            r#"SELECT src FROM "a_b/c.csv""#,
        )
        .await;
        assert_eq!(ok_res.unwrap().unwrap().rows, [[Some("underscore".into())]]);
        assert_eq!(loaded, vec!["a_b/c.csv"]);

        // 4. Bounded catalog scan truncates cleanly, and unindexed files remain queryable via quoted path.
        let (small_catalog, trunc) = discover_tables(&repo, "main", 2, 10).await.unwrap();
        assert!(trunc);
        assert_eq!(small_catalog.len(), 2);
        let (ok_unindexed, loaded) = run_sql(
            &repo,
            "main",
            &small_catalog,
            true,
            r#"SELECT v FROM "orders_2025.csv""#,
        )
        .await;
        assert_eq!(ok_unindexed.unwrap().unwrap().rows, [[Some("42".into())]]);
        assert_eq!(loaded, vec!["orders_2025.csv"]);
    }
}
