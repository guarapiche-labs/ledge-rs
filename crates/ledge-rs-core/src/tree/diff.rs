//! Differences between trees: every changed path, or whether a prefix changed.

use std::collections::HashSet;
use std::sync::Arc;

use super::{Change, ChildRef, FETCH_CONCURRENCY, Io, Node, Trees};
use crate::entry::Entry;
use crate::error::Result;
use crate::id::TreeId;

impl Io<'_> {
    /// Differences between two trees, in path order. Leaves present in both
    /// trees are skipped without being loaded.
    pub(super) async fn diff(&self, left: TreeId, right: TreeId) -> Result<Vec<Change>> {
        if left == right {
            return Ok(Vec::new());
        }
        let (lr, rr) = futures::try_join!(self.leaf_refs(left), self.leaf_refs(right))?;
        let lset: HashSet<_> = lr.iter().map(|c| c.id).collect();
        let rset: HashSet<_> = rr.iter().map(|c| c.id).collect();
        let lonly: Vec<_> = lr
            .iter()
            .filter(|c| !rset.contains(&c.id))
            .map(|c| c.id)
            .collect();
        let ronly: Vec<_> = rr
            .iter()
            .filter(|c| !lset.contains(&c.id))
            .map(|c| c.id)
            .collect();
        let (ln, rn) = futures::try_join!(self.load_many(lonly), self.load_many(ronly))?;
        let flatten = |nodes: Vec<Arc<Node>>| -> Vec<(String, Entry)> {
            nodes
                .iter()
                .flat_map(|n| match &**n {
                    Node::Leaf(e) => e.clone(),
                    Node::Inner { .. } => Vec::new(),
                })
                .collect()
        };
        let (left_entries, right_entries) = (flatten(ln), flatten(rn));
        // Keys in a shared leaf are identical on both sides, and every key
        // lives in exactly one leaf per tree, so a merge-join of the unshared
        // leaves finds every difference.
        let mut out = Vec::new();
        join(&left_entries, &right_entries, usize::MAX, &mut out);
        Ok(out)
    }

    /// Differences between two trees, in path order, after `after`: at most
    /// `limit`. The flag says whether more follow. Loads the inner nodes, and
    /// the unshared leaves from `after` on, a few at a time (design 0023).
    pub(super) async fn diff_page(
        &self,
        left: TreeId,
        right: TreeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Change>, bool)> {
        if left == right {
            return Ok((Vec::new(), false));
        }
        let (lr, rr) = futures::try_join!(self.leaf_refs(left), self.leaf_refs(right))?;
        let mut sides = [Side::new(&lr, &rr, after), Side::new(&rr, &lr, after)];
        let want = limit.saturating_add(1);
        let mut out = Vec::new();
        let mut leaves = 4;
        loop {
            let [l, r] = &mut sides;
            futures::try_join!(l.fill(self, leaves), r.fill(self, leaves))?;
            // Up to here, both sides are complete: a key is on a side, or not.
            let bound = match (l.complete_to(), r.complete_to()) {
                (Some(a), Some(b)) => Some(a.min(b).to_owned()),
                (a, b) => a.or(b).map(ToOwned::to_owned),
            };
            let (a, b) = (l.take(bound.as_deref()), r.take(bound.as_deref()));
            join(&a, &b, want, &mut out);
            if out.len() == want || bound.is_none() {
                let more = out.len() > limit;
                out.truncate(limit);
                return Ok((out, more));
            }
            leaves = (leaves * 2).min(FETCH_CONCURRENCY);
        }
    }
}

/// One tree's leaves that the other tree doesn't have, read a few at a time.
struct Side {
    leaves: std::vec::IntoIter<ChildRef>,
    after: Option<String>,
    /// Read, and not compared yet.
    entries: Vec<(String, Entry)>,
    /// The last key read so far.
    last: Option<String>,
}

impl Side {
    fn new(own: &[ChildRef], other: &[ChildRef], after: Option<&str>) -> Self {
        let shared: HashSet<TreeId> = other.iter().map(|c| c.id).collect();
        let start = after.map_or(0, |a| own.partition_point(|c| c.last_key.as_str() <= a));
        let leaves: Vec<ChildRef> = own[start..]
            .iter()
            .filter(|c| !shared.contains(&c.id))
            .cloned()
            .collect();
        Self {
            leaves: leaves.into_iter(),
            after: after.map(ToOwned::to_owned),
            entries: Vec::new(),
            last: None,
        }
    }

    async fn fill(&mut self, io: &Io<'_>, n: usize) -> Result<()> {
        let next: Vec<ChildRef> = self.leaves.by_ref().take(n).collect();
        if let Some(c) = next.last() {
            self.last = Some(c.last_key.clone());
        }
        for node in io.load_many(next.iter().map(|c| c.id).collect()).await? {
            if let Node::Leaf(entries) = &*node {
                let after = self.after.as_deref();
                let new = entries
                    .iter()
                    .filter(|(k, _)| after.is_none_or(|a| k.as_str() > a));
                self.entries.extend(new.cloned());
            }
        }
        Ok(())
    }

    /// The key up to which everything has been read; `None` for all of it.
    fn complete_to(&self) -> Option<&str> {
        if self.leaves.len() == 0 {
            None
        } else {
            self.last.as_deref()
        }
    }

    /// The entries read up to `bound`, which are then done with.
    fn take(&mut self, bound: Option<&str>) -> Vec<(String, Entry)> {
        let n = bound.map_or(self.entries.len(), |b| {
            self.entries.partition_point(|(k, _)| k.as_str() <= b)
        });
        self.entries.drain(..n).collect()
    }
}

/// Append the differences between two sorted lists to `out`, until it holds
/// `want`.
fn join(
    left_entries: &[(String, Entry)],
    right_entries: &[(String, Entry)],
    want: usize,
    out: &mut Vec<Change>,
) {
    let (mut i, mut j) = (0, 0);
    while out.len() < want && (i < left_entries.len() || j < right_entries.len()) {
        let order = match (left_entries.get(i), right_entries.get(j)) {
            (Some((ka, _)), Some((kb, _))) => ka.cmp(kb),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        match order {
            std::cmp::Ordering::Less => {
                let (k, e) = &left_entries[i];
                out.push(Change {
                    path: k.clone(),
                    left: Some(e.clone()),
                    right: None,
                });
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                let (k, e) = &right_entries[j];
                out.push(Change {
                    path: k.clone(),
                    left: None,
                    right: Some(e.clone()),
                });
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                let ((k, ea), (_, eb)) = (&left_entries[i], &right_entries[j]);
                if !ea.same_as(eb) {
                    out.push(Change {
                        path: k.clone(),
                        left: Some(ea.clone()),
                        right: Some(eb.clone()),
                    });
                }
                i += 1;
                j += 1;
            }
        }
    }
}

impl Trees {
    /// `true` if any entry under `prefix` differs between the two trees
    /// (by [`Entry::same_as`], so re-uploading identical bytes is no change).
    ///
    /// Compares the ids of the leaves that cover the prefix's key range, so
    /// an unchanged directory costs no leaf reads; only when those leaves
    /// differ (a change inside the range, or next to it in a shared leaf) are
    /// they loaded and their entries in the range compared.
    pub async fn prefix_changed(&self, left: TreeId, right: TreeId, prefix: &str) -> Result<bool> {
        if left == right {
            return Ok(false);
        }
        let (lr, rr) = futures::try_join!(self.leaf_refs(left), self.leaf_refs(right))?;
        let covering = |refs: &[ChildRef]| -> Vec<TreeId> {
            let start = refs.partition_point(|c| c.last_key.as_str() < prefix);
            refs[start..]
                .iter()
                .take_while({
                    // every leaf up to (and including) the first one that ends past the range
                    let mut done = false;
                    move |c| {
                        let take = !done;
                        done = !c.last_key.starts_with(prefix) && c.last_key.as_str() > prefix;
                        take
                    }
                })
                .map(|c| c.id)
                .collect()
        };
        let (lc, rc) = (covering(&lr), covering(&rr));
        if lc == rc {
            return Ok(false);
        }
        let (ln, rn) = futures::try_join!(self.load_many(lc), self.load_many(rc))?;
        let in_range = |nodes: &[Arc<Node>]| -> Vec<(String, Entry)> {
            nodes
                .iter()
                .flat_map(|n| match &**n {
                    Node::Leaf(e) => e.clone(),
                    Node::Inner { .. } => Vec::new(),
                })
                .filter(|(k, _)| k.starts_with(prefix))
                .collect()
        };
        let (a, b) = (in_range(&ln), in_range(&rn));
        Ok(a.len() != b.len()
            || a.iter()
                .zip(&b)
                .any(|((ka, ea), (kb, eb))| ka != kb || !ea.same_as(eb)))
    }
}
