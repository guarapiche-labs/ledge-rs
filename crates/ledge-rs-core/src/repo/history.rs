//! Path history: the commits that changed a file or directory, as
//! `git log --first-parent -- <path>`. See design note 0008.

use super::{Repository, validate_path};
use crate::error::Result;
use crate::id::{CommitId, TreeId};
use crate::model::Commit;

/// One page of a path history (see [`Repository::history_page`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryPage {
    /// Commits that changed the path, newest first.
    pub commits: Vec<(CommitId, Commit)>,
    /// The last commit examined, if the walk stopped before the root (at
    /// `limit` results or after `max_scan` commits). Continue from its first
    /// parent (`<id>~1`).
    pub next: Option<CommitId>,
}

impl Repository {
    /// Commits on the first-parent history of `reference` that changed
    /// `path`, newest first, at most `limit` (uncommitted changes are
    /// ignored, as in [`Repository::log`]).
    ///
    /// `path` names a file and the directory `path/` (like a git pathspec);
    /// with a trailing `/` it names only the directory; `""` matches every
    /// commit that changed anything. A commit "changed" the path if the path's entries differ from
    /// its first parent's (a root commit: from nothing). Merges count when
    /// they brought a change in from the merged branch.
    ///
    /// Cost: one lookup per commit walked, until `limit` matches are found
    /// or history ends. Use [`Repository::history_page`] to bound the walk.
    pub async fn history(
        &self,
        reference: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<(CommitId, Commit)>> {
        Ok(self
            .history_page(reference, path, limit, usize::MAX)
            .await?
            .commits)
    }

    /// Like [`Repository::history`], but examines at most `max_scan`
    /// commits, and reports where to continue.
    pub async fn history_page(
        &self,
        reference: &str,
        path: &str,
        limit: usize,
        max_scan: usize,
    ) -> Result<HistoryPage> {
        if !path.is_empty() {
            validate_path(path)?;
        }
        let mut out = HistoryPage::default();
        if limit == 0 || max_scan == 0 {
            return Ok(out);
        }
        let mut id = self.resolve(reference).await?;
        let mut scanned = 0;
        loop {
            let c = self.commit_info(id).await?;
            let parent = c.parents.first().copied();
            let parent_tree = match parent {
                Some(p) => Some(self.commit_info(p).await?.tree),
                None => None,
            };
            scanned += 1;
            let changed = self.path_changed(parent_tree, c.tree, path).await?;
            if changed {
                out.commits.push((id, c));
            }
            match parent {
                None => return Ok(out),
                Some(_) if out.commits.len() >= limit || scanned >= max_scan => {
                    out.next = Some(id);
                    return Ok(out);
                }
                Some(p) => id = p,
            }
        }
    }

    /// `true` if `path` (see [`Repository::history`]) differs between the
    /// trees `old` (`None`: nothing, for a root commit) and `new`.
    async fn path_changed(&self, old: Option<TreeId>, new: TreeId, path: &str) -> Result<bool> {
        let trees = &self.inner.trees;
        let Some(old) = old else {
            // Root commit: changed if anything matches the path.
            if !path.is_empty() && !path.ends_with('/') && trees.get(new, path).await?.is_some() {
                return Ok(true);
            }
            let dir = if path.is_empty() || path.ends_with('/') {
                path.to_owned()
            } else {
                format!("{path}/")
            };
            return Ok(!trees.scan(new, &dir).await?.is_empty());
        };
        if old == new {
            return Ok(false);
        }
        let dir = if path.is_empty() || path.ends_with('/') {
            path.to_owned()
        } else {
            let (a, b) = futures::try_join!(trees.get(old, path), trees.get(new, path))?;
            let file_changed = match (a, b) {
                (Some(a), Some(b)) => !a.same_as(&b),
                (None, None) => false,
                _ => true,
            };
            if file_changed {
                return Ok(true);
            }
            format!("{path}/")
        };
        trees.prefix_changed(old, new, &dir).await
    }
}
