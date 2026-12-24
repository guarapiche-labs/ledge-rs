//! Reading trees: leaf references, lookups, prefix scans and directory listings.

use std::collections::HashSet;

use super::{Child, ChildRef, FETCH_CONCURRENCY, Io, Node, after_dir, resume_key};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::TreeId;

impl Io<'_> {
    /// All leaf references of a tree, in key order (loads every inner node).
    pub(super) async fn leaf_refs(&self, root: TreeId) -> Result<Vec<ChildRef>> {
        let node = self.load(root).await?;
        let mut frontier = match &*node {
            Node::Leaf(entries) => {
                return Ok(entries
                    .last()
                    .map(|(k, _)| ChildRef {
                        last_key: k.clone(),
                        id: root,
                        count: entries.len() as u64,
                    })
                    .into_iter()
                    .collect());
            }
            Node::Inner { level: 1, children } => return Ok(children.clone()),
            Node::Inner { children, .. } => children.clone(),
        };
        loop {
            let nodes = self
                .load_many(frontier.iter().map(|c| c.id).collect())
                .await?;
            let mut next = Vec::new();
            let mut at_leaves = false;
            for n in nodes {
                match &*n {
                    Node::Inner { level, children } => {
                        at_leaves = *level == 1;
                        next.extend(children.iter().cloned());
                    }
                    Node::Leaf(_) => {
                        return Err(Error::corrupt(root.to_string(), "unbalanced tree"));
                    }
                }
            }
            if at_leaves {
                return Ok(next);
            }
            frontier = next;
        }
    }

    /// Ids of every node in the tree (for experiments and garbage collection).
    pub(super) async fn node_ids(&self, root: TreeId) -> Result<HashSet<TreeId>> {
        let mut out = HashSet::from([root]);
        let mut frontier = vec![root];
        while !frontier.is_empty() {
            let nodes = self.load_many(std::mem::take(&mut frontier)).await?;
            for n in nodes {
                if let Node::Inner { children, .. } = &*n {
                    for c in children {
                        if out.insert(c.id) && !matches!(n.as_ref(), Node::Inner { level: 1, .. }) {
                            frontier.push(c.id);
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Look up one path.
    pub(super) async fn get(&self, root: TreeId, path: &str) -> Result<Option<Entry>> {
        let mut id = root;
        loop {
            let node = self.load(id).await?;
            match &*node {
                Node::Leaf(entries) => {
                    return Ok(entries
                        .binary_search_by(|(k, _)| k.as_str().cmp(path))
                        .ok()
                        .map(|i| entries[i].1.clone()));
                }
                Node::Inner { children, .. } => {
                    let i = children.partition_point(|c| c.last_key.as_str() < path);
                    match children.get(i) {
                        Some(c) => id = c.id,
                        None => return Ok(None),
                    }
                }
            }
        }
    }

    /// All entries whose path starts with `prefix`, in order.
    pub(super) async fn scan(&self, root: TreeId, prefix: &str) -> Result<Vec<(String, Entry)>> {
        let refs = self.leaf_refs(root).await?;
        let start = refs.partition_point(|c| c.last_key.as_str() < prefix);
        let mut out = Vec::new();
        for batch in refs[start..].chunks(FETCH_CONCURRENCY) {
            let nodes = self.load_many(batch.iter().map(|c| c.id).collect()).await?;
            for n in nodes {
                let Node::Leaf(entries) = &*n else {
                    return Err(Error::corrupt(root.to_string(), "expected leaf"));
                };
                for (k, e) in entries {
                    if k.starts_with(prefix) {
                        out.push((k.clone(), e.clone()));
                    } else if k.as_str() > prefix {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }

    /// The children of directory `prefix` (`""` or ending in `/`): files
    /// directly in it and its sub-directories, in key order, starting after
    /// `after`. At most `limit`; the flag says whether more follow.
    ///
    /// A sub-directory costs one leaf read at most: after emitting `d/` the
    /// walk jumps to the first key past it ([`after_dir`]), skipping the
    /// leaves in between (design 0006).
    pub(super) async fn children(
        &self,
        root: TreeId,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Child>, bool)> {
        let refs = self.leaf_refs(root).await?;
        let mut from = after.map_or_else(|| prefix.to_owned(), resume_key);
        if from.as_str() < prefix {
            prefix.clone_into(&mut from);
        }
        let mut out = Vec::new();
        loop {
            let i = refs.partition_point(|c| c.last_key.as_str() < from.as_str());
            let Some(leaf) = refs.get(i) else {
                return Ok((out, false));
            };
            let node = self.load(leaf.id).await?;
            let Node::Leaf(entries) = &*node else {
                return Err(Error::corrupt(root.to_string(), "expected leaf"));
            };
            let mut j = entries.partition_point(|(k, _)| k.as_str() < from.as_str());
            while let Some((k, e)) = entries.get(j) {
                // k >= from >= prefix: past the directory once it stops matching
                if !k.starts_with(prefix) {
                    return Ok((out, false));
                }
                if out.len() == limit {
                    return Ok((out, true));
                }
                if let Some(pos) = k[prefix.len()..].find('/') {
                    let dir = k[..=prefix.len() + pos].to_owned();
                    from = after_dir(&dir);
                    out.push(Child::Dir(dir));
                    j = entries.partition_point(|(k, _)| k.as_str() < from.as_str());
                } else {
                    out.push(Child::File(k.clone(), e.clone()));
                    from = format!("{k}\0");
                    j += 1;
                }
            }
            // Every key of this leaf is now below `from`, so the next search
            // lands on a later leaf.
        }
    }
}
