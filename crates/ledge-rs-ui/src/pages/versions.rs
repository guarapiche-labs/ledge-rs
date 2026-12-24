//! Which commits changed a file, and when each file of a directory last changed.

use super::{
    Commit, CommitId, DIR_PAGE, Entry, HashMap, Html, LAST_CHANGE_DEPTH, Repo, Ui, ago, html, short,
};

/// When `path` last changed on `reference`.
pub(super) enum LastChange {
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
pub(super) struct Versions {
    /// The version at the ref is not committed yet (staged on a branch).
    pub(super) uncommitted: bool,
    /// Commits that changed the file, newest first, with the entry each
    /// left (`None`: the commit deleted it).
    pub(super) changes: Vec<(CommitId, Commit, Option<Entry>)>,
    /// Commits searched.
    pub(super) searched: usize,
    /// The search reached the first commit, so `changes` is complete.
    pub(super) complete: bool,
}

impl Versions {
    /// When the version at the ref was made.
    pub(super) fn last(&self) -> LastChange {
        match self.changes.first() {
            _ if self.uncommitted => LastChange::Uncommitted,
            Some((id, c, _)) => LastChange::Commit(*id, Box::new(c.clone())),
            None => LastChange::Older(self.searched),
        }
    }
}

/// The commits among the last `depth` on `reference` (first parent) that
/// changed `path`: one `stat` per commit.
pub(super) async fn file_versions(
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
pub(super) async fn dir_last_changes(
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

pub(super) fn last_change_html(ui: &Ui, repo: &str, l: &LastChange) -> Html {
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
