//! Files: the directory tree and listing, the file view (an editable query for
//! tables, a preview otherwise), raw downloads, and the go-to box.

use super::layout::{Nav, Page, crumbs_html, path_crumbs};
#[cfg(feature = "sql")]
use super::studio::MAX_SQL_SCANNED;
#[cfg(feature = "sql")]
use super::studio::MAX_SQL_TABLES;
#[cfg(feature = "sql")]
use super::studio::discover_tables;
#[cfg(feature = "sql")]
use super::studio::run_sql;
use super::versions::{LastChange, Versions, dir_last_changes, file_versions, last_change_html};
use super::widgets::{query_box, result_panel};
use super::{
    Arc, Bytes, DIR_PAGE, Entry, Error, HashMap, Html, LAST_CHANGE_DEPTH, Listing, PREVIEW_BYTES,
    Path, Query, Repo, Response, St, State, Table, Ui, UiResult, VERSION_ROWS, Who, ago, enc, html,
    short, size, src,
};
use super::{Deserialize, IntoResponse, diff, header, sql};

#[derive(Deserialize)]
pub(crate) struct RefPath {
    #[serde(rename = "ref")]
    pub(super) reference: Option<String>,
    #[serde(default)]
    pub(super) path: String,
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
pub(super) fn parent_dir(path: &str) -> &str {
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
    pub(super) reference: Option<String>,
    #[serde(default)]
    pub(super) path: String,
    /// Continue the directory after this path (the previous page's last).
    pub(super) after: Option<String>,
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
    pub(super) reference: Option<String>,
    #[serde(default)]
    pub(super) path: String,
    /// The query on a tabular file (default: its first rows).
    pub(super) q: Option<String>,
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
        let result = file_query(Arc::clone(&r), &reference, &path, &entry, &query).await;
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
    repo: Arc<dyn Repo>,
    reference: &str,
    path: &str,
    entry: &Entry,
    query: &str,
) -> Option<std::result::Result<Table, sql::SqlError>> {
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
                match discover_tables(repo.as_ref(), reference, MAX_SQL_TABLES, MAX_SQL_SCANNED)
                    .await
                {
                    Ok(t) => t,
                    Err(e) => return Some(Err(sql::SqlError::Storage(e.to_string()))),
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
    pub(super) reference: Option<String>,
    /// What to find: a branch, tag, commit id (prefix), path or ref expression.
    #[serde(default)]
    pub(super) q: String,
    /// The ref switcher's free-text form: the page to reload at `ref`.
    pub(super) to: Option<String>,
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
