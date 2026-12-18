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
use ledge_rs_core::{Change, Commit, CommitId, Entry, Error, Repo};
use maud::{DOCTYPE, Markup, html};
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

/// `*` and `?` glob, as used by protected-branch patterns.
fn glob(pattern: &str, name: &str) -> bool {
    fn m(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => m(&p[1..], n) || (!n.is_empty() && m(p, &n[1..])),
            (Some(b'?'), Some(_)) => m(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => m(&p[1..], &n[1..]),
            _ => false,
        }
    }
    m(pattern.as_bytes(), name.as_bytes())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Nav {
    Repos,
    Branches,
    Files,
    Commits,
    Compare,
    Sql,
}

struct Page<'a> {
    ui: &'a Ui,
    viewer: Option<&'a Viewer>,
    repo: Option<&'a str>,
    reference: Option<&'a str>,
    nav: Nav,
    title: String,
    crumbs: Vec<(String, Option<String>)>,
}

impl<'a> Page<'a> {
    fn new(ui: &'a Ui, who: &'a Who, nav: Nav, title: impl Into<String>) -> Self {
        Self {
            ui,
            viewer: who.as_ref().map(|Extension(v)| v),
            repo: None,
            reference: None,
            nav,
            title: title.into(),
            crumbs: Vec::new(),
        }
    }

    fn in_repo(mut self, repo: &'a str, reference: Option<&'a str>) -> Self {
        self.repo = Some(repo);
        self.reference = reference;
        self.crumbs
            .push(("Repositories".into(), Some(self.ui.base.clone())));
        self.crumbs
            .push((repo.to_owned(), Some(self.ui.repo_url(repo, ""))));
        self
    }

    fn crumb(mut self, label: impl Into<String>, href: Option<String>) -> Self {
        self.crumbs.push((label.into(), href));
        self
    }

    fn render(self, body: &Markup) -> Markup {
        let base = &self.ui.base;
        let item = |nav: Nav, href: String, label: &str, icon: &str| {
            html! {
                a.active[self.nav == nav] href=(href) { span.icon { (icon) } (label) }
            }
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
                body { div.layout {
                    nav.sidebar {
                        a.brand href=(base) {
                            (LOGO)
                            div { div.name { "ledge" } div.ver { "v" (ledge_rs_core::VERSION) } }
                        }
                        div.nav {
                            (item(Nav::Repos, base.clone(), "Repositories", "▤"))
                        }
                        @if let Some(repo) = self.repo {
                            div.caps { "Repository" }
                            div.nav {
                                a href=(self.ui.repo_url(repo, "")) { span.dot {} (repo) }
                            }
                            @let r = self.reference.unwrap_or("");
                            @let q = if r.is_empty() { String::new() } else { format!("?ref={}", enc(r)) };
                            div.nav {
                                (item(Nav::Branches, self.ui.repo_url(repo, ""), "Branches", "⑂"))
                                (item(Nav::Files, self.ui.repo_url(repo, &format!("/tree{q}")), "Files", "▢"))
                                (item(Nav::Commits, self.ui.repo_url(repo, &format!("/log{q}")), "Commits", "●"))
                                (item(Nav::Compare, self.ui.repo_url(repo, "/compare"), "Compare", "±"))
                                (item(Nav::Sql, self.ui.repo_url(repo, &format!("/sql{q}")), "SQL", "⌕"))
                            }
                        }
                        div.foot {
                            @if let Some(v) = self.viewer {
                                div { "Signed in as " b { (v.name) } }
                                @if let Some(out) = &v.logout {
                                    form method="post" action=(out) { button type="submit" { "Sign out" } }
                                }
                            }
                        }
                    }
                    main {
                        div.topbar {
                            div.crumbs {
                                @for (i, (label, href)) in self.crumbs.iter().enumerate() {
                                    @if i > 0 { span.sep { "/" } }
                                    @match href {
                                        Some(h) => a href=(h) { (label) },
                                        None => span.here { (label) },
                                    }
                                }
                            }
                        }
                        (body)
                    }
                } }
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

fn data_table(t: &Table, row_class: &str, sign: Option<&str>) -> Markup {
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

/// Removed rows, then added rows, under one header.
#[cfg(feature = "sql")]
fn row_diff_table(d: &sql::RowDiff) -> Markup {
    let columns = if d.removed.columns.is_empty() {
        &d.added.columns
    } else {
        &d.removed.columns
    };
    let rows = d
        .removed
        .rows
        .iter()
        .map(|r| ("row-del", "−", r))
        .chain(d.added.rows.iter().map(|r| ("row-add", "+", r)));
    html! {
        div.scroll { table.grid.data {
            thead { tr { th.fit { "±" } @for c in columns { th { (c) } } } }
            tbody { @for (class, sign, row) in rows {
                tr class=(class) {
                    td.fit { (sign) }
                    @for v in row { @match v { Some(v) => td { (v) }, None => td.null { "null" } } }
                }
            } }
        } }
    }
}

fn commit_rows(ui: &Ui, repo: &str, commits: &[(CommitId, Commit)]) -> Markup {
    html! {
        table.grid {
            thead { tr { th { "Commit" } th { "Message" } th { "Author" } th { "Committer" } th { "When" } } }
            tbody {
                @for (id, c) in commits {
                    @let id = id.to_string();
                    tr {
                        td { a.sha href=(ui.commit_url(repo, &id)) { (short(&id)) } }
                        td { (c.message) @if c.parents.len() > 1 { " " span.chip.plain { "merge" } } }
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
    Commit(CommitId, Commit),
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
                Some((pid, pc)) => LastChange::Commit(pid, pc),
                None => LastChange::Uncommitted,
            });
        }
        newer = here;
        prev = Some((id, c));
    }
    // Reached the end of history (or the search depth): the oldest commit seen
    // is the change if history ended, otherwise we don't know.
    match prev {
        Some((id, c)) if c.parents.is_empty() => Ok(LastChange::Commit(id, c)),
        _ => Ok(LastChange::Older(DEPTH)),
    }
}

fn last_change_html(ui: &Ui, repo: &str, l: &LastChange) -> Markup {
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

pub(crate) async fn home(State(ui): St, who: Who) -> UiResult<Markup> {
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
                    thead { tr { th { "Repository" } th { "Default branch" } th.num { "Branches" } th { "Last commit" } th { "When" } } }
                    tbody {
                        @for (name, default, branches, head) in &rows {
                            tr {
                                td { a href=(ui.repo_url(name, "")) { b { (name) } } }
                                td { span.chip.protected { (default) } }
                                td.num { (branches) }
                                @if let Some((id, c)) = head {
                                    td { a.sha href=(ui.commit_url(name, &id.to_string())) { (short(&id.to_string())) } " " (c.message) }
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
        .crumb("Repositories", None)
        .render(&body))
}

pub(crate) async fn repo(State(ui): St, who: Who, Path(name): Path<String>) -> UiResult<Markup> {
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
                thead { tr { th { "Branch" } th { "Head" } th { "Message" } th { "Author" } th { "When" } th {} } }
                tbody {
                    @for (b, id, c, dirty, prot) in &branches {
                        @let id = id.to_string();
                        tr {
                            td {
                                a href=(ui.tree_url(&name, b, "")) { span.chip.protected[*prot] { (b) } }
                                @if *dirty > 0 { " " span.chip.changed title="uncommitted changes" { (dirty) " uncommitted" } }
                            }
                            td { a.sha href=(ui.commit_url(&name, &id)) { (short(&id)) } }
                            td { (c.message) }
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
                        tr { td { a href=(ui.tree_url(&name, t, "")) { span.chip.plain { (t) } } } td { a.sha href=(ui.commit_url(&name, &id)) { (short(&id)) } } }
                    } }
                }
            }
        }
    };
    Ok(Page::new(&ui, &who, Nav::Branches, name.clone())
        .in_repo(&name, None)
        .render(&body))
}

// ---- files -------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct RefPath {
    #[serde(rename = "ref")]
    reference: Option<String>,
    #[serde(default)]
    path: String,
}

fn ref_bar(ui: &Ui, repo: &str, branches: &[String], current: &str, action: &str) -> Markup {
    html! {
        form.bar method="get" action=(ui.repo_url(repo, action)) {
            label for="ref" { "Ref" }
            select id="ref" name="ref" onchange="this.form.submit()" {
                @if !branches.iter().any(|b| b == current) { option selected value=(current) { (current) } }
                @for b in branches { option value=(b) selected[b == current] { (b) } }
            }
            noscript { button type="submit" { "Go" } }
        }
    }
}

pub(crate) async fn tree(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<RefPath>,
) -> UiResult<Markup> {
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
    let branches = r.branches().await?;
    let tabular = entries
        .iter()
        .filter(|(p, _)| sql::format_of(p).is_some())
        .count();
    let body = html! {
        h1 { "Files" }
        p.sub { "at " b.mono { (reference) } @if !prefix.is_empty() { " / " b.mono { (prefix) } } " · " b { (entries.len()) } " objects" }
        (ref_bar(&ui, &name, &branches, &reference, "/tree"))
        div.panel {
            @if entries.is_empty() {
                div.empty { "Nothing here yet." }
            } @else {
                table.grid {
                    thead { tr { th { "Name" } th.num { "Size" } th { "Written" } th {} } }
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
        .crumb(reference.clone(), None)
        .render(&body))
}

async fn preview(format: Option<Format>, bytes: &Bytes) -> Markup {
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
) -> UiResult<Markup> {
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
        .crumb(reference.clone(), Some(ui.tree_url(&name, &reference, "")))
        .crumb(q.path.clone(), None)
        .render(&body))
}

/// Raw bytes, always as a download (never rendered by the browser).
pub(crate) async fn raw(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<RefPath>,
) -> UiResult<Response> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let bytes = r
        .get(&reference, &q.path)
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
        ],
        bytes,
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
) -> UiResult<Markup> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let limit = q.limit.unwrap_or(100).min(1000);
    let commits = r.log(&reference, limit).await?;
    let branches = r.branches().await?;
    let body = html! {
        h1 { "Commits" }
        p.sub { "first-parent history of " b.mono { (reference) } }
        (ref_bar(&ui, &name, &branches, &reference, "/log"))
        div.panel { (commit_rows(&ui, &name, &commits)) }
        @if commits.len() == limit {
            a.btn href={ (ui.log_url(&name, &reference)) "&limit=" (limit * 4) } { "More" }
        }
    };
    Ok(
        Page::new(&ui, &who, Nav::Commits, format!("{name}: commits"))
            .in_repo(&name, Some(&reference))
            .crumb(reference.clone(), None)
            .render(&body),
    )
}

/// Versions of one file: every commit (in the last 200) that changed it.
pub(crate) async fn history(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<RefPath>,
) -> UiResult<Markup> {
    const DEPTH: usize = 200;
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let commits = r.log(&reference, DEPTH).await?;
    // (commit, entry at that commit), newest first, keeping only commits where it changed.
    let mut versions: Vec<(CommitId, Commit, Option<Entry>)> = Vec::new();
    let mut states = Vec::with_capacity(commits.len());
    for (id, c) in commits {
        let e = r.stat(&id.to_string(), &q.path).await?;
        states.push((id, c, e));
    }
    for i in 0..states.len() {
        let older = states.get(i + 1).map(|s| &s.2);
        let here = &states[i].2;
        let changed = match (here, older) {
            (Some(a), Some(Some(b))) => !a.same_as(b),
            (None, Some(None) | None) => false,
            _ => true,
        };
        if changed {
            versions.push(states[i].clone());
        }
    }
    let tabular = sql::format_of(&q.path).is_some();
    let body = html! {
        h1.mono { (q.path) }
        p.sub { "versions on " b.mono { (reference) } " · " b { (versions.len()) } " changes in the last " (states.len()) " commits" }
        div.panel {
            @if versions.is_empty() { div.empty { "No committed versions in this range." } } @else {
                table.grid {
                    thead { tr { th { "Commit" } th { "Message" } th { "Author" } th { "Committed" } th.num { "Size" } th {} } }
                    tbody {
                        @for (i, (id, c, e)) in versions.iter().enumerate() {
                            @let id = id.to_string();
                            @let prev = versions.get(i + 1).map(|v| v.0.to_string());
                            tr {
                                td { a.sha href=(ui.commit_url(&name, &id)) { (short(&id)) } }
                                td { (c.message) }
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
            .crumb(reference.clone(), Some(ui.tree_url(&name, &reference, "")))
            .crumb(
                q.path.clone(),
                Some(ui.blob_url(&name, &reference, &q.path)),
            )
            .crumb("history", None)
            .render(&body),
    )
}

pub(crate) async fn commit(
    State(ui): St,
    who: Who,
    Path((name, id)): Path<(String, String)>,
) -> UiResult<Markup> {
    let r = src(&ui, &who).repo(&name).await?;
    let cid = r.resolve(&id).await?;
    let c = r.commit_info(cid).await?;
    let full = cid.to_string();
    let changes = match c.parents.first() {
        Some(p) => r.diff(&p.to_string(), &full).await?,
        None => Vec::new(),
    };
    let base = c.parents.first().map(ToString::to_string);
    let files = render_changes(&ui, &name, r.as_ref(), base.as_deref(), &full, &changes).await;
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
        .crumb(short(&full).to_owned(), None)
        .render(&body))
}

// ---- compare ------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct CompareQuery {
    base: Option<String>,
    head: Option<String>,
}

pub(crate) async fn compare(
    State(ui): St,
    who: Who,
    Path(name): Path<String>,
    Query(q): Query<CompareQuery>,
) -> UiResult<Markup> {
    let r = src(&ui, &who).repo(&name).await?;
    let branches = r.branches().await?;
    let base = q.base.unwrap_or_else(|| r.default_branch().to_owned());
    let head = q.head.unwrap_or_else(|| {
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
    let files = render_changes(&ui, &name, r.as_ref(), Some(&base), &head, &changes).await;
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
            .crumb(format!("{base}...{head}"), None)
            .render(&body),
    )
}

fn kind(c: &Change) -> &'static str {
    match (&c.left, &c.right) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        _ => "changed",
    }
}

async fn fetch(repo: &dyn Repo, reference: Option<&str>, path: &str, e: Option<&Entry>) -> Bytes {
    match (reference, e) {
        (Some(r), Some(e)) if e.size <= sql::MAX_INPUT => {
            repo.get(r, path).await.ok().flatten().unwrap_or_default()
        }
        _ => Bytes::new(),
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
) -> Markup {
    let mut panels = Vec::new();
    let (mut plus, mut minus) = (0, 0);
    for (i, c) in changes.iter().enumerate() {
        if i >= MAX_DIFFED_FILES {
            break;
        }
        let old = fetch(repo, base, &c.path, c.left.as_ref()).await;
        let new = fetch(repo, Some(head), &c.path, c.right.as_ref()).await;
        let (content, stats) = file_diff(&c.path, c, old, new).await;
        plus += stats.0;
        minus += stats.1;
        panels.push((c, content, stats));
    }
    let k = kind;
    html! {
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
    }
}

/// One file's diff: row-level for tables (when the SQL engine is built in),
/// unified for text, a summary otherwise. Returns (markup, (added, removed)).
async fn file_diff(path: &str, c: &Change, old: Bytes, new: Bytes) -> (Markup, (usize, usize)) {
    #[cfg(feature = "sql")]
    if let Some(f) = sql::format_of(path) {
        let rows = match (&c.left, &c.right) {
            (Some(_), Some(_)) => sql::row_diff(f, old.clone(), new.clone(), ROWS).await,
            (None, Some(_)) => {
                sql::query(vec![("t".into(), f, new.clone())], "SELECT * FROM t", ROWS)
                    .await
                    .map(|added| sql::RowDiff {
                        added,
                        ..Default::default()
                    })
            }
            (Some(_), None) => {
                sql::query(vec![("t".into(), f, old.clone())], "SELECT * FROM t", ROWS)
                    .await
                    .map(|removed| sql::RowDiff {
                        removed,
                        ..Default::default()
                    })
            }
            (None, None) => Ok(sql::RowDiff::default()),
        };
        if let Ok(d) = rows {
            let stats = (d.added.rows.len(), d.removed.rows.len());
            let more = d.added.truncated || d.removed.truncated;
            return (
                html! {
                    @if d.added.rows.is_empty() && d.removed.rows.is_empty() {
                        div.empty { "Same rows; the bytes differ (order, formatting or metadata)." }
                    } @else {
                        (row_diff_table(&d))
                        @if more { div.empty { "Showing the first " (ROWS) " rows on each side." } }
                    }
                },
                stats,
            );
        }
        // Not comparable as tables (e.g. schema change): fall back to text.
    }
    #[cfg(not(feature = "sql"))]
    let _ = (path, c);
    match (diff::as_text(&old), diff::as_text(&new)) {
        (Some(o), Some(n)) => (diff::unified(o, n), diff::stats(o, n)),
        _ => (
            html! { div.empty { "Binary or large file: " (size(old.len() as u64)) " → " (size(new.len() as u64)) } },
            (0, 0),
        ),
    }
}

// ---- SQL ---------------------------------------------------------------------------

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
) -> UiResult<Markup> {
    let r = src(&ui, &who).repo(&name).await?;
    let reference = q.reference.unwrap_or_else(|| r.default_branch().to_owned());
    let tables: Vec<(String, String, Entry)> = r
        .list(&reference, "")
        .await?
        .into_iter()
        .filter(|(p, _)| sql::format_of(p).is_some())
        .map(|(p, e)| (sql::table_name(&p), p, e))
        .collect();
    let query = if q.q.trim().is_empty() {
        tables
            .first()
            .map_or_else(String::new, |(t, ..)| format!("SELECT * FROM {t} LIMIT 20"))
    } else {
        q.q.clone()
    };
    let result = run_sql(r.as_ref(), &reference, &tables, &query).await;
    let mut refs = r.branches().await?;
    refs.extend(r.tags().await?.into_iter().map(|(t, _)| t));
    let lower = query.to_ascii_lowercase();
    let mut changes = std::collections::HashMap::new();
    for (t, p, _) in &tables {
        if lower.contains(t.as_str()) {
            changes.insert(t.clone(), last_change(r.as_ref(), &reference, p).await?);
        }
    }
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
        div.panel {
            div.head { span.title { "Tables" } span { (tables.len()) } }
            @if tables.is_empty() { div.empty { "No CSV, TSV, Parquet or JSON-lines files at this ref." } } @else {
                table.grid {
                    thead { tr { th { "Table" } th { "File" } th.num { "Size" } th { "Written" } th { "Last commit" } } }
                    tbody { @for (t, p, e) in &tables {
                        tr {
                            td.mono { a href=(ui.sql_url(&name, &reference, &format!("SELECT * FROM {t} LIMIT 20"))) { (t) } }
                            td.mono.muted { a href=(ui.blob_url(&name, &reference, p)) { (p) } }
                            td.num { (size(e.size)) }
                            td.mono.muted { (ago(e.mtime_ms)) }
                            td { @if let Some(l) = changes.get(t) { (last_change_html(&ui, &name, l)) } @else {
                                a.muted href=(ui.repo_url(&name, &format!("/history?ref={}&path={}", enc(&reference), enc(p)))) { "history" }
                            } }
                        }
                    } }
                }
            }
        }
    };
    Ok(Page::new(&ui, &who, Nav::Sql, format!("{name}: SQL"))
        .in_repo(&name, Some(&reference))
        .crumb(reference.clone(), None)
        .crumb("SQL", None)
        .render(&body))
}

/// Run `query`, loading only the tables it mentions. `None` if there is no query.
#[cfg_attr(not(feature = "sql"), allow(clippy::unused_async))]
async fn run_sql(
    repo: &dyn Repo,
    reference: &str,
    tables: &[(String, String, Entry)],
    query: &str,
) -> Option<std::result::Result<Table, String>> {
    if query.trim().is_empty() {
        return None;
    }
    #[cfg(feature = "sql")]
    {
        let lower = query.to_ascii_lowercase();
        let mut inputs = Vec::new();
        let mut total = 0u64;
        for (t, p, e) in tables {
            if !lower.contains(t.as_str()) {
                continue;
            }
            total += e.size;
            if total > sql::MAX_INPUT {
                return Some(Err(format!(
                    "the tables in this query exceed {} in total",
                    size(sql::MAX_INPUT)
                )));
            }
            let bytes = match repo.get(reference, p).await {
                Ok(Some(b)) => b,
                Ok(None) => continue,
                Err(e) => return Some(Err(e.to_string())),
            };
            inputs.push((t.clone(), sql::format_of(p)?, bytes));
        }
        Some(sql::query(inputs, query, 1000).await)
    }
    #[cfg(not(feature = "sql"))]
    {
        let _ = (repo, reference, tables);
        Some(Err("this build has no SQL engine (feature `sql`)".into()))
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
}
