//! Applying changes to a tree, rewriting only the leaves they touch.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::node::is_boundary;
use super::{ChildRef, Io, Node};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::TreeId;

impl Io<'_> {
    /// Apply changes (`None` = delete) to a tree, rewriting only the leaves
    /// they touch and the inner levels above them.
    ///
    /// A put whose entry has the same identity as the existing one keeps the
    /// existing entry, so no-op writes do not change the tree.
    pub(super) async fn apply(
        &self,
        root: TreeId,
        changes: BTreeMap<String, Option<Entry>>,
    ) -> Result<TreeId> {
        if changes.is_empty() {
            return Ok(root);
        }
        let refs = self.leaf_refs(root).await?;
        if refs.is_empty() {
            let entries = changes
                .into_iter()
                .filter_map(|(k, e)| e.map(|e| (k, e)))
                .collect();
            return self.build(entries).await;
        }

        // Assign each change to the leaf whose key range covers it; keys past
        // the end go to the last leaf.
        let mut groups: BTreeMap<usize, Vec<(String, Option<Entry>)>> = BTreeMap::new();
        for (k, e) in changes {
            let i = refs.partition_point(|c| c.last_key < k).min(refs.len() - 1);
            groups.entry(i).or_default().push((k, e));
        }

        // Load the leaves with changes concurrently, in one round (#328), and
        // hold them here: the bounded cache may not keep them.
        let dirty: Vec<usize> = groups.keys().copied().collect();
        let mut leaves: BTreeMap<usize, Arc<Node>> = dirty
            .iter()
            .copied()
            .zip(
                self.load_many(dirty.iter().map(|&i| refs[i].id).collect())
                    .await?,
            )
            .collect();

        let mut out: Vec<ChildRef> = Vec::with_capacity(refs.len() + groups.len());
        let mut i = 0;
        while i < refs.len() {
            if !groups.contains_key(&i) {
                out.push(refs[i].clone());
                i += 1;
                continue;
            }
            // A dirty run: merge changes into consecutive leaves until the run
            // ends on a chunk boundary (or the tree ends), then re-chunk it.
            // Boundaries depend only on keys, so the result is identical to
            // rebuilding the whole tree.
            let mut run: Vec<(String, Entry)> = Vec::new();
            loop {
                let node = match leaves.remove(&i) {
                    Some(n) => n,
                    None => self.load(refs[i].id).await?,
                };
                let Node::Leaf(entries) = &*node else {
                    return Err(Error::corrupt(root.to_string(), "expected leaf"));
                };
                let ch = groups.remove(&i).unwrap_or_default();
                merge_into(&mut run, entries, ch);
                i += 1;
                let on_boundary = run
                    .last()
                    .is_some_and(|(k, _)| is_boundary(0, k, self.trees.cfg.leaf_target));
                if i >= refs.len() || on_boundary {
                    break;
                }
            }
            out.extend(self.write_leaves(run).await?);
        }
        self.build_from_leaf_refs(out).await
    }
}

/// Merge sorted `changes` into sorted `entries`, appending the result to `out`.
fn merge_into(
    out: &mut Vec<(String, Entry)>,
    entries: &[(String, Entry)],
    changes: Vec<(String, Option<Entry>)>,
) {
    let mut ch = changes.into_iter().peekable();
    for (k, e) in entries {
        while let Some((ck, _)) = ch.peek() {
            if ck >= k {
                break;
            }
            let (ck, ce) = ch.next().expect("peeked");
            if let Some(ce) = ce {
                out.push((ck, ce));
            }
        }
        match ch.peek() {
            Some((ck, _)) if ck == k => {
                let (_, ce) = ch.next().expect("peeked");
                match ce {
                    Some(ce) if ce.same_as(e) => out.push((k.clone(), e.clone())),
                    Some(ce) => out.push((k.clone(), ce)),
                    None => {}
                }
            }
            _ => out.push((k.clone(), e.clone())),
        }
    }
    for (ck, ce) in ch {
        if let Some(ce) = ce {
            out.push((ck, ce));
        }
    }
}
