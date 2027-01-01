//! The page frame: app bar with repository and ref switchers, tabs, path
//! crumbs, and the page widths (design 0003, layout v1).

use super::{DOCTYPE, Extension, Html, Ui, Viewer, Who, enc, html, src};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Nav {
    Repos,
    Overview,
    Files,
    Commits,
    Compare,
    Sql,
}

/// How much of the window a page uses (design 0003, layout v1).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Width {
    /// Reading pages: capped and centred.
    Read,
    /// Data pages: wider (1,600 px), also centred.
    Wide,
}

/// Entries in the ref switcher's menu, per kind.
const REF_MENU: usize = 30;

pub(super) struct Page<'a> {
    pub(super) ui: &'a Ui,
    pub(super) who: &'a Who,
    pub(super) repo: Option<&'a str>,
    pub(super) reference: Option<&'a str>,
    /// This page under the repository (path and query without `ref`), so
    /// the ref switcher can reload it at another ref.
    pub(super) here: String,
    pub(super) nav: Nav,
    pub(super) width: Width,
    pub(super) title: String,
    pub(super) crumbs: Vec<(String, Option<String>)>,
    /// Branches and tags the handler already listed, for the ref switcher.
    pub(super) refs: Option<(Vec<String>, Vec<String>)>,
}

impl<'a> Page<'a> {
    pub(super) fn new(ui: &'a Ui, who: &'a Who, nav: Nav, title: impl Into<String>) -> Self {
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
    pub(super) fn with_refs<'t>(
        mut self,
        branches: &[String],
        tags: impl IntoIterator<Item = &'t String>,
    ) -> Self {
        let b = branches.iter().take(REF_MENU).cloned().collect();
        let t = tags.into_iter().take(REF_MENU).cloned().collect();
        self.refs = Some((b, t));
        self
    }

    pub(super) fn in_repo(mut self, repo: &'a str, reference: Option<&'a str>) -> Self {
        self.repo = Some(repo);
        self.reference = reference;
        self
    }

    /// The page to reload when another ref is picked (default: Files).
    pub(super) fn here(mut self, here: impl Into<String>) -> Self {
        self.here = here.into();
        self
    }

    pub(super) fn width(mut self, width: Width) -> Self {
        self.width = width;
        self
    }

    pub(super) fn crumb(mut self, label: impl Into<String>, href: Option<String>) -> Self {
        self.crumbs.push((label.into(), href));
        self
    }

    /// Crumbs for `path` at `reference` (see [`path_crumbs`]).
    pub(super) fn path(mut self, repo: &str, reference: &str, path: &str) -> Self {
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

    pub(super) async fn render(mut self, body: &Html) -> Html {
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
                        @if let Some(warn) = self.viewer().and_then(|v| v.warning.as_deref()) {
                            div.notice.warn role="status" { (warn) }
                        }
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
pub(super) fn path_crumbs(
    ui: &Ui,
    repo: &str,
    reference: &str,
    path: &str,
) -> Vec<(String, Option<String>)> {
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
pub(super) fn crumbs_html(crumbs: &[(String, Option<String>)]) -> Html {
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
