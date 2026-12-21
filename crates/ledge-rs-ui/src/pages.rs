//! Page handlers and the shared layout.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use ledge_rs_core::{Change, Commit, CommitId, Entry, Error, Repo, glob_match as glob};
use maud::{DOCTYPE, Html, html};
use serde::Deserialize;

use crate::sql::{self, Format, Table};
use crate::{LOGO, Ui, UiResult, Viewer, diff};

type St = State<Arc<Ui>>;
type Who = Option<Extension<Viewer>>;

/// Files with a full diff on one compare page; the rest are listed only.
const MAX_DIFFED_FILES: usize = 50;
/// Rows shown per table preview or row diff.
const ROWS: usize = 200;
/// Rows in a file preview.
#[cfg(feature = "sql")]
const PREVIEW_ROWS: usize = 20;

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
        }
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

    /// Crumbs for `path` at `reference`: the repository root, then each
    /// directory (linked to Files), then the last segment.
    fn path(mut self, repo: &str, reference: &str, path: &str) -> Self {
        let ui = self.ui;
        self = self.crumb(repo.to_owned(), Some(ui.tree_url(repo, reference, "")));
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
            self = self.crumb((*part).to_owned(), href);
        }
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

    async fn render(self, body: &Html) -> Html {
        let base = &self.ui.base;
        let (branches, tags) = match self.repo {
            Some(repo) => self.refs(repo).await,
            None => (Vec::new(), Vec::new()),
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
                }
                body {
                    header.appbar {
                        a.brand href=(base) title={ "ledge v" (ledge_rs_core::VERSION) } { (LOGO) span { "ledge" } }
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
                        @if !self.crumbs.is_empty() {
                            div.path {
                                @for (i, (label, href)) in self.crumbs.iter().enumerate() {
                                    @if i > 0 { span.sep { "/" } }
                                    @match href {
                                        Some(h) => a href=(h) { (label) },
                                        None => b { (label) },
                                    }
                                }
                            }
                        }
                        (body)
                    }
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

fn data_table(t: &Table, row_class: &str, sign: Option<&str>) -> Html {
    html! {
        div.scroll { table.grid.data {
            thead { tr {
                @if sign.is_some() { th { "±" } }
                @for c in &t.columns { th { (c) } }
            } }
            tbody {
                @for row in &t.rows {
                    tr class=(row_class) {
                        @if let Some(s) = sign { td { (s) } }
                        @for v in row {
                            @match v {
                                Some(v) => td { (v) },
                                None => td.null { "null" },
                            }
                        }
                    }
                }
            }
        } }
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
    let removed = ledge_rs_tables::display_rows(&d.removed, ROWS)?;
    let added = ledge_rs_tables::display_rows(&d.added, ROWS)?;
    let more = d.removed.num_rows() > ROWS || d.added.num_rows() > ROWS;
    let rows = removed
        .iter()
        .map(|r| ("row-del", "−", r))
        .chain(added.iter().map(|r| ("row-add", "+", r)));
    Ok(html! {
        div.scroll { table.grid.data {
            thead { tr { th.fit { "±" } @for c in &columns { th { (c) } } } }
            tbody { @for (class, sign, row) in rows {
                tr class=(class) {
                    td.fit { (sign) }
                    @for v in row { @match v { Some(v) => td { (v) }, None => td.null { "null" } } }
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

/// Walk first-parent history (at most 50 commits) for the commit that last changed `path`.
async fn last_change(
    repo: &dyn Repo,
    reference: &str,
    path: &str,
) -> ledge_rs_core::Result<LastChange> {
    const DEPTH: usize = 50;
    let commits = repo.log(reference, DEPTH + 1).await?;
    let current = repo.stat(reference, path).await?;
    let same = |a: &Option<Entry>, b: &Option<Entry>| match (a, b) {
        (Some(a), Some(b)) => a.same_as(b),
        (None, None) => true,
        _ => false,
    };
    let mut newer = current;
    let mut prev: Option<(CommitId, Commit)> = None;
    for (id, c) in commits {
        let here = repo.stat(&id.to_string(), path).await?;
        if !same(&here, &newer) {
            return Ok(match prev {
                Some((pid, pc)) => LastChange::Commit(pid, Box::new(pc)),
                None => LastChange::Uncommitted,
            });
        }
        newer = here;
        prev = Some((id, c));
    }
    // Reached the end of history (or the search depth): the oldest commit seen
    // is the change if history ended, otherwise we don't know.
    match prev {
        Some((id, c)) if c.parents.is_empty() => Ok(LastChange::Commit(id, Box::new(c))),
        _ => Ok(LastChange::Older(DEPTH)),
    }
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
    branches.sort_by_key(|(b, ..)| *b != default);
    let tags = r.tags().await?;
    let body = html! {
        h1 { (name) }
        p.sub {
            "default branch " b { (default) } " · "
            b { (branches.len()) } " branches · " b { (tags.len()) } " tags"
            @if !protected.is_empty() { " · protected: " b.mono { (protected.join(", ")) } }
        }
        div.panel {
            div.head { span.title { "Branches" } }
            table.grid {
                thead { tr { th { "Branch" } th { "Head" } th.x { "Message" } th { "Author" } th { "When" } th {} } }
                tbody {
                    @for (b, id, c, dirty, prot) in &branches {
                        @let id = id.to_string();
                        tr {
                            td {
                                a href=(ui.tree_url(&name, b, "")) { span.chip.protected[*prot] { (b) } }
                                @if *dirty > 0 { " " span.chip.changed title="uncommitted changes" { (dirty) " uncommitted" } }
                            }
                            td { a.sha href=(ui.commit_url(&name, &id)) { (short(&id)) } }
                            td.x title=(c.message) { (c.message) }
                            td.mono.muted { (author(c)) }
                            td.mono.muted { (ago(c.time_ms)) }
                            td { @if *b != default {
                                a.btn href=(ui.compare_url(&name, &default, b)) { "Compare" }
                            } }
                        }
                    }
                }
            }
        }
        @if !tags.is_empty() {
            div.panel {
                div.head { span.title { "Tags" } }
                table.grid {
                    tbody { @for (t, id) in &tags {
                        @let id = id.to_string();
                        tr { td { a href=(ui.tree_url(&name, t, "")) { span.chip.plain { (t) } } } td.x { a.sha href=(ui.commit_url(&name, &id)) { (short(&id)) } } }
                    } }
                }
            }
        }
    };
    Ok(Page::new(&ui, &who, Nav::Overview, name.clone())
        .in_repo(&name, Some(&default))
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

pub(crate) async fn tree(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<RefPath>,
) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let prefix = if q.path.is_empty() || q.path.ends_with('/') {
        q.path.clone()
    } else {
        format!("{}/", q.path)
    };
    let entries = r.list(&reference, &prefix).await?;
    let mut dirs = BTreeSet::new();
    let mut files = Vec::new();
    for (path, e) in &entries {
        let rest = &path[prefix.len()..];
        match rest.split_once('/') {
            Some((d, _)) => {
                dirs.insert(d.to_owned());
            }
            None => files.push((path, rest, e)),
        }
    }
    let tabular = entries
        .iter()
        .filter(|(p, _)| sql::format_of(p).is_some())
        .count();
    let body = html! {
        h1 { "Files" }
        p.sub { "at " b.mono { (reference) } @if !prefix.is_empty() { " / " b.mono { (prefix) } } " · " b { (entries.len()) } " objects" }
        div.panel {
            @if entries.is_empty() {
                div.empty { "Nothing here yet." }
            } @else {
                table.grid {
                    thead { tr { th.x { "Name" } th.num { "Size" } th { "Written" } th {} } }
                    tbody {
                        @if !prefix.is_empty() {
                            @let up = prefix.trim_end_matches('/').rsplit_once('/').map_or("", |(p, _)| p);
                            tr { td { a href=(ui.tree_url(&name, &reference, up)) { span.icon { "↰" } ".." } } td {} td {} td {} }
                        }
                        @for d in &dirs {
                            tr { td { a href=(ui.tree_url(&name, &reference, &format!("{prefix}{d}/"))) { span.icon { "▸" } (d) "/" } } td {} td {} td {} }
                        }
                        @for (path, leaf, e) in &files {
                            tr {
                                td {
                                    @if sql::format_of(path).is_some() {
                                        a href=(ui.sql_url(&name, &reference, &sql::default_query(path))) title="Open in SQL" { span.icon { "⊞" } (leaf) }
                                    } @else {
                                        a href=(ui.blob_url(&name, &reference, path)) { span.icon { "·" } (leaf) }
                                    }
                                }
                                td.num { (size(e.size)) }
                                td.mono.muted { (ago(e.mtime_ms)) }
                                td { @if sql::format_of(path).is_some() {
                                    a.btn href=(ui.blob_url(&name, &reference, path)) { "Details" }
                                } }
                            }
                        }
                    }
                }
            }
        }
        @if tabular > 0 { p.muted { (tabular) " tabular files can be queried with SQL." } }
    };
    Ok(Page::new(&ui, &who, Nav::Files, format!("{name}: files"))
        .in_repo(&name, Some(&reference))
        .here(format!("/tree?path={}", enc(&q.path)))
        .path(&name, &reference, &q.path)
        .render(&body)
        .await)
}

#[cfg_attr(not(feature = "sql"), allow(clippy::unused_async))]
async fn preview(format: Option<Format>, bytes: &Bytes) -> Html {
    #[cfg(feature = "sql")]
    if let Some(f) = format {
        return match sql::query(
            vec![("t".into(), f, bytes.clone())],
            "SELECT * FROM t",
            PREVIEW_ROWS,
        )
        .await
        {
            Ok(t) => html! {
                (data_table(&t, "", None))
                @if t.truncated { div.empty { "First " (PREVIEW_ROWS) " rows." } }
            },
            Err(e) => html! { div.notice.error { "Could not read as a table: " (e) } },
        };
    }
    #[cfg(not(feature = "sql"))]
    let _ = format;
    if let Some(t) = diff::as_text(bytes) {
        html! { pre.file { (t) } }
    } else {
        html! { div.empty { "Binary or large file (" (size(bytes.len() as u64)) "). Use Download." } }
    }
}

pub(crate) async fn blob(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<RefPath>,
) -> UiResult<Html> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let entry = r
        .stat(&reference, &q.path)
        .await?
        .ok_or_else(|| Error::NotFound(format!("{reference}:{}", q.path)))?;
    let format = sql::format_of(&q.path);
    let content = if entry.size > sql::MAX_INPUT {
        html! { div.empty { "Too large to preview (" (size(entry.size)) ")." } }
    } else {
        let bytes = r.get(&reference, &q.path).await?.unwrap_or_default();
        preview(format, &bytes).await
    };
    let dir = q.path.rsplit_once('/').map_or("", |(d, _)| d);
    let changed = last_change(r.as_ref(), &reference, &q.path).await?;
    let body = html! {
        h1.mono { (q.path) }
        p.sub {
            "at " b.mono { (reference) } " · " (last_change_html(&ui, &name, &changed))
        }
        p.sub {
            b { (size(entry.size)) }
            @if let Some(ct) = &entry.content_type { " · " (ct) }
            " · checksum " span.mono { (short(&entry.checksum)) }
            " · written " (ago(entry.mtime_ms))
            " · " a href=(ui.repo_url(&name, &format!("/history?ref={}&path={}", enc(&reference), enc(&q.path)))) { "history" }
        }
        form.bar {
            a.btn href=(ui.repo_url(&name, &format!("/raw?ref={}&path={}", enc(&reference), enc(&q.path)))) { "Download" }
            a.btn href=(ui.tree_url(&name, &reference, dir)) { "Folder" }
            @if format.is_some() {
                a.btn href=(ui.sql_url(&name, &reference, &sql::default_query(&q.path))) { "Query with SQL" }
            }
        }
        @if !entry.metadata.is_empty() {
            div.panel { div.head { span.title { "Metadata" } } table.grid { tbody {
                @for (k, v) in &entry.metadata { tr { td.mono { (k) } td.mono { (v) } } }
            } } }
        }
        div.panel { (content) }
    };
    Ok(Page::new(&ui, &who, Nav::Files, q.path.clone())
        .in_repo(&name, Some(&reference))
        .here(format!("/blob?path={}", enc(&q.path)))
        .path(&name, &reference, &q.path)
        .render(&body)
        .await)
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
pub(crate) async fn history(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<RefPath>,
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
    let tabular = sql::format_of(&q.path).is_some();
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
                                        @if tabular {
                                            a.btn href=(ui.sql_url(&name, &id, &sql::default_query(&q.path))) { "Query" } " "
                                        } @else {
                                            a.btn href=(ui.blob_url(&name, &id, &q.path)) { "View" } " "
                                        }
                                    }
                                    @if let Some(p) = &prev {
                                        a.btn href={ (ui.compare_url(&name, p, &id)) "#" (enc(&q.path)) } { "Diff vs previous" }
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
                Some(ui.blob_url(&name, &reference, &q.path)),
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
    let files = render_changes(&ui, &name, r.as_ref(), base.as_deref(), &full, &changes).await?;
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
    let files = render_changes(&ui, &name, r.as_ref(), Some(&base), &head, &changes).await?;
    let select = |id: &str, current: &str| {
        html! {
            select id=(id) name=(id) {
                @if !branches.iter().any(|b| b == current) { option selected value=(current) { (current) } }
                @for b in &branches { option value=(b) selected[b == current] { (b) } }
            }
        }
    };
    let body = html! {
        h1 { "Compare" }
        p.sub { "what " b.mono { (head) } " changes relative to " b.mono { (base) } }
        form.bar method="get" action=(ui.repo_url(&name, "/compare")) {
            label for="base" { "Base" } (select("base", &base))
            span.muted { "←" }
            label for="head" { "Head" } (select("head", &head))
            button.primary type="submit" { "Compare" }
        }
        @if !new_commits.is_empty() {
            div.panel {
                div.head { span.title { "Commits" } span { (new_commits.len()) } }
                (commit_rows(&ui, &name, &new_commits))
            }
        }
        (files)
    };
    Ok(
        Page::new(&ui, &who, Nav::Compare, format!("{name}: {base}...{head}"))
            .in_repo(&name, Some(&head))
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

/// The contents of one side of a change, for its diff. A side that doesn't
/// exist (added or removed file) or is too large to diff is empty. A storage
/// error is an error: it must never render as an empty file, which would show
/// a made-up "every line deleted" diff (#190).
async fn fetch(
    repo: &dyn Repo,
    reference: Option<&str>,
    path: &str,
    e: Option<&Entry>,
) -> ledge_rs_core::Result<Bytes> {
    match (reference, e) {
        (Some(r), Some(e)) if e.size <= sql::MAX_INPUT => Ok(repo
            .get(r, path)
            .await?
            .ok_or_else(|| ledge_rs_core::Error::NotFound(format!("{path} at {r}")))?),
        _ => Ok(Bytes::new()),
    }
}

/// The changed-files summary and one diff panel per file.
async fn render_changes(
    ui: &Ui,
    repo_name: &str,
    repo: &dyn Repo,
    base: Option<&str>,
    head: &str,
    changes: &[Change],
) -> ledge_rs_core::Result<Html> {
    let mut panels = Vec::new();
    let (mut plus, mut minus) = (0, 0);
    for (i, c) in changes.iter().enumerate() {
        if i >= MAX_DIFFED_FILES {
            break;
        }
        let old = fetch(repo, base, &c.path, c.left.as_ref()).await?;
        let new = fetch(repo, Some(head), &c.path, c.right.as_ref()).await?;
        let (content, stats) = file_diff(&c.path, c, &old, &new);
        plus += stats.0;
        minus += stats.1;
        panels.push((c, content, stats));
    }
    let k = kind;
    Ok(html! {
        div.panel {
            div.head {
                span.title { "Changed files" } span { (changes.len()) }
                span.spacer {}
                span.stats { span.plus { "+" (plus) } span.minus { "−" (minus) } }
            }
            @if changes.is_empty() { div.empty { "No changes." } } @else {
                table.grid { tbody {
                    @for c in changes {
                        tr {
                            td.fit { span.chip.(k(c)) { (k(c)) } }
                            td.mono { a href={ "#" (enc(&c.path)) } { (c.path) } }
                            td.num { @if let Some(e) = &c.right { (size(e.size)) } @else if let Some(e) = &c.left { (size(e.size)) } }
                        }
                    }
                } }
            }
        }
        @for (c, content, (p, m)) in &panels {
            div.panel id=(enc(&c.path)) {
                div.head {
                    span.chip.(k(c)) { (k(c)) }
                    @let link_ref = if c.right.is_some() { head } else { base.unwrap_or(head) };
                    a.title href=(ui.blob_url(repo_name, link_ref, &c.path)) { (c.path) }
                    span.spacer {}
                    span.stats { span.plus { "+" (p) } span.minus { "−" (m) } }
                }
                (content)
            }
        }
        @if changes.len() > MAX_DIFFED_FILES {
            p.muted { "Diffs are shown for the first " (MAX_DIFFED_FILES) " files." }
        }
    })
}

/// One file's diff: row-level for tables, unified for text, a summary
/// otherwise. Returns (markup, (added, removed)).
fn file_diff(path: &str, c: &Change, old: &Bytes, new: &Bytes) -> (Html, (usize, usize)) {
    if let Some(f) = sql::format_of(path) {
        let old_side = c.left.as_ref().map(|_| old.clone());
        let new_side = c.right.as_ref().map(|_| new.clone());
        // Not comparable as tables (e.g. changed columns): fall back to text.
        if let Ok(d) = ledge_rs_tables::diff_bytes(path, f, old_side, new_side)
            && let Ok(m) = row_diff_table(&d)
        {
            return (m, (d.added.num_rows(), d.removed.num_rows()));
        }
    }
    match (diff::as_text(old), diff::as_text(new)) {
        (Some(o), Some(n)) => (diff::unified(o, n), diff::stats(o, n)),
        _ => (
            html! { div.empty { "Binary or large file: " (size(old.len() as u64)) " → " (size(new.len() as u64)) } },
            (0, 0),
        ),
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
    let mut name_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (t, ..) in &tables {
        *name_counts.entry(t.as_str()).or_default() += 1;
    }
    let query_for = |t: &str, p: &str| {
        if name_counts.get(t).copied().unwrap_or(0) > 1 {
            sql::exact_path_query(p)
        } else {
            format!("SELECT * FROM {t} LIMIT 20")
        }
    };
    let query = if q.q.trim().is_empty() {
        tables
            .first()
            .map_or_else(String::new, |(t, p, _)| query_for(t, p))
    } else {
        q.q.clone()
    };
    let (result, queried_paths) =
        run_sql(r.as_ref(), &reference, &tables, catalog_truncated, &query).await;
    let mut refs = r.branches().await?;
    refs.extend(r.tags().await?.into_iter().map(|(t, _)| t));
    let mut changes = std::collections::HashMap::new();
    for p in &queried_paths {
        changes.insert(p.clone(), last_change(r.as_ref(), &reference, p).await?);
    }
    let collisions = name_counts.values().filter(|&&c| c > 1).count();
    let tables_panel = sql_tables_panel(
        &ui,
        &name,
        &reference,
        &tables,
        &name_counts,
        &changes,
        catalog_truncated,
        collisions,
    );
    let body = html! {
        h1 { "SQL" }
        p.sub { "read-only queries over the tabular files at " b.mono { (reference) } " (CSV, TSV, Parquet, JSON lines)" }
        form method="get" action=(ui.repo_url(&name, "/sql")) {
            div.bar.panel style="padding:12px 18px;display:flex;gap:10px;align-items:center" {
                label for="ref" { "Ref" }
                input id="ref" name="ref" list="refs" value=(reference) title="branch, tag, commit id or expression such as main~3";
                datalist id="refs" { @for b in &refs { option value=(b) {} } }
                span.muted { "branch, tag, commit or " code { "main~3" } }
                span.spacer {}
                button.primary type="submit" { "Run" }
            }
            textarea name="q" spellcheck="false" { (query) }
        }
        div style="height:14px" {}
        @match &result {
            None => {},
            Some(Ok(t)) => div.panel {
                div.head { span.title { "Result" } span { (t.rows.len()) " rows" @if t.truncated { " (truncated)" } } }
                @if t.rows.is_empty() { div.empty { "No rows." } } @else { (data_table(t, "", None)) }
            },
            Some(Err(e)) => div.notice.error { (e) },
        }
        (tables_panel)
    };
    Ok(Page::new(&ui, &who, Nav::Sql, format!("{name}: SQL"))
        .in_repo(&name, Some(&reference))
        .here(format!("/sql?q={}", enc(&q.q)))
        .render(&body)
        .await)
}

#[allow(clippy::too_many_arguments)]
fn sql_tables_panel(
    ui: &Ui,
    name: &str,
    reference: &str,
    tables: &[(String, String, Entry)],
    name_counts: &std::collections::HashMap<&str, usize>,
    changes: &std::collections::HashMap<String, LastChange>,
    catalog_truncated: bool,
    collisions: usize,
) -> Html {
    html! {
        div.panel {
            div.head {
                span.title { "Tables" }
                span { (tables.len()) @if catalog_truncated { "+" } }
            }
            @if collisions > 0 {
                div.empty {
                    "Some paths share a sanitized table name; quote the exact file path in SQL (e.g. "
                    code { "\"dir/file.parquet\"" } ")."
                }
            }
            @if tables.is_empty() { div.empty { "No CSV, TSV, Parquet or JSON-lines files at this ref." } } @else {
                table.grid {
                    thead { tr { th { "Table" } th.x { "File" } th.num { "Size" } th { "Written" } th { "Last commit" } } }
                    tbody { @for (t, p, e) in tables {
                        @let collided = name_counts.get(t.as_str()).copied().unwrap_or(0) > 1;
                        @let q = if collided { sql::exact_path_query(p) } else { format!("SELECT * FROM {t} LIMIT 20") };
                        tr {
                            td.mono {
                                a href=(ui.sql_url(name, reference, &q)) {
                                    @if collided { (sql::quoted_ident(p)) } @else { (t) }
                                }
                            }
                            td.mono.muted { a href=(ui.blob_url(name, reference, p)) { (p) } }
                            td.num { (size(e.size)) }
                            td.mono.muted { (ago(e.mtime_ms)) }
                            td { @if let Some(l) = changes.get(p) { (last_change_html(ui, name, l)) } @else {
                                a.muted href=(ui.repo_url(name, &format!("/history?ref={}&path={}", enc(reference), enc(p)))) { "history" }
                            } }
                        }
                    } }
                }
                @if catalog_truncated {
                    div.empty {
                        "Showing the first " (tables.len()) " discovered tables. Query any file directly by quoting its path, e.g. "
                        code { "SELECT * FROM \"path/to/file.parquet\" LIMIT 20" } "."
                    }
                }
            }
        }
    }
}

/// Run `query`, loading only the tables referenced in its SQL AST, and return
/// `(result, loaded_file_paths)`. `None` result if `query` is blank.
#[cfg_attr(not(feature = "sql"), allow(clippy::unused_async))]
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
                        "the tables in this query exceed {} in total",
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

        (Some(sql::query(inputs, query, 1000).await), loaded_paths)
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
