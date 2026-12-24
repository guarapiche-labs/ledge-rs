//! Differences between trees: every changed path, or whether a prefix changed.

use std::collections::HashSet;
use std::sync::Arc;

use super::{Change, ChildRef, Io, Node, Trees};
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
        let (mut i, mut j) = (0, 0);
        while i < left_entries.len() || j < right_entries.len() {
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
        Ok(out)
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
