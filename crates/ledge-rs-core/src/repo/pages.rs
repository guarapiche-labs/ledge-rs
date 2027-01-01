//! Listings and diffs one page at a time (design 0023): each page costs its
//! own size, not the repository's.

use std::collections::BTreeMap;

use super::{Repository, Resolved};
use crate::entry::Entry;
use crate::error::Result;
use crate::tree::Change;

/// One page of a listing or a diff, in path order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page<T> {
    /// The page's items.
    pub items: Vec<T>,
    /// Pass it as `after` for the next page; `None` on the last one.
    pub next: Option<String>,
}

impl<T> Page<T> {
    /// The page of `items` (sorted by `path`) after `after`: for backends
    /// that can only make the whole list.
    pub(crate) fn cut(
        items: Vec<T>,
        path: impl Fn(&T) -> &str,
        after: Option<&str>,
        limit: usize,
    ) -> Self {
        let mut rest = items
            .into_iter()
            .skip_while(|i| after.is_some_and(|a| path(i) <= a));
        let items: Vec<T> = rest.by_ref().take(limit.max(1)).collect();
        let more = rest.next().is_some();
        Self::new(items, path, more)
    }

    fn new(items: Vec<T>, path: impl Fn(&T) -> &str, more: bool) -> Self {
        let next = items.last().filter(|_| more).map(|i| path(i).to_owned());
        Self { items, next }
    }
}

impl Repository {
    /// One page of the entries under `prefix` on `reference` (a branch
    /// includes uncommitted changes), in path order: at most `limit` (at
    /// least 1), after `after`. Pages of a branch can come from different
    /// commits if it moves in between; pass a commit id to pin them.
    pub async fn list_page(
        &self,
        reference: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<(String, Entry)>> {
        let limit = limit.max(1);
        let (tree, staged) = match self.resolve_full(reference).await? {
            Resolved::Branch(state) => {
                let tree = self.commit_info(state.commit).await?.tree;
                let mut staged = self
                    .read_staged(&state.tokens(), &state.compacted, Some(prefix))
                    .await?;
                staged.retain(|p, _| p.starts_with(prefix) && after.is_none_or(|a| p.as_str() > a));
                (tree, staged)
            }
            Resolved::Commit(id) => (self.commit_info(id).await?.tree, BTreeMap::new()),
        };
        // A staged delete removes at most one committed entry, so this many
        // are enough to fill the page.
        let deletes = staged.values().filter(|e| e.is_none()).count();
        let (committed, more) = self
            .inner
            .trees
            .scan_page(tree, prefix, after, limit.saturating_add(deletes))
            .await?;
        if staged.is_empty() {
            return Ok(Page::new(committed, |(p, _)| p, more));
        }
        // Staged paths past the last committed one read belong to a later
        // page: committed ones may come before them.
        let bound = committed.last().filter(|_| more).map(|(p, _)| p.clone());
        let mut merged: BTreeMap<String, Entry> = committed.into_iter().collect();
        let mut more = more;
        for (path, entry) in staged {
            if bound.as_ref().is_some_and(|b| path > *b) {
                break;
            }
            match entry {
                Some(e) => merged.insert(path, e),
                None => merged.remove(&path),
            };
        }
        more |= merged.len() > limit;
        let items = merged.into_iter().take(limit).collect();
        Ok(Page::new(items, |(p, _): &(String, Entry)| p, more))
    }

    /// One page of the committed differences between two refs, in path
    /// order: at most `limit` (at least 1), after `after`. Pages of refs that
    /// move in between don't belong together; pass commit ids to pin them.
    pub async fn diff_page(
        &self,
        left: &str,
        right: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<Change>> {
        let (l, r) = futures::try_join!(self.resolve(left), self.resolve(right))?;
        let (lc, rc) = futures::try_join!(self.commit_info(l), self.commit_info(r))?;
        let trees = &self.inner.trees;
        let (changes, more) = trees
            .diff_page(lc.tree, rc.tree, after, limit.max(1))
            .await?;
        Ok(Page::new(changes, |c| &c.path, more))
    }
}
