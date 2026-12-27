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

    /// The leaves that hold the first `need` keys from `from` on (or all of
    /// them, if there are fewer), in key order, without a look at the rest of
    /// the tree: a child's `count` says when enough are below it. Stops past
    /// `prefix`, which `from` starts with or equals.
    async fn leaves_from(
        &self,
        root: TreeId,
        prefix: &str,
        from: &str,
        need: usize,
    ) -> Result<Vec<TreeId>> {
        let mut level = vec![root];
        loop {
            let nodes = self.load_many(level).await?;
            // All nodes of a level are leaves, or none are.
            let Some(Node::Inner { .. }) = nodes.first().map(|n| &**n) else {
                return Ok(Vec::new()); // `root` itself is a leaf: see `scan_page`
            };
            let mut below: Vec<TreeId> = Vec::new();
            let mut at_leaves = false;
            // Keys surely at or after `from`: all but those of the first
            // child, which `from` may fall in the middle of.
            let mut sure = 0u64;
            'level: for n in &nodes {
                let Node::Inner { level, children } = &**n else {
                    return Err(Error::corrupt(root.to_string(), "unbalanced tree"));
                };
                at_leaves = *level == 1;
                for c in &children[children.partition_point(|c| c.last_key.as_str() < from)..] {
                    if !below.is_empty() {
                        sure += c.count;
                    }
                    below.push(c.id);
                    let past = c.last_key.as_str() > prefix && !c.last_key.starts_with(prefix);
                    if past || sure >= need as u64 {
                        break 'level;
                    }
                }
            }
            if at_leaves || below.is_empty() {
                return Ok(below);
            }
            level = below;
        }
    }

    /// Entries whose path starts with `prefix`, in order, after `after`: at
    /// most `limit`. The flag says whether more follow. Reads the leaves it
    /// returns, and the inner nodes above them (design 0023).
    pub(super) async fn scan_page(
        &self,
        root: TreeId,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<(String, Entry)>, bool)> {
        // `after` itself is excluded: the next possible key ends in a NUL.
        let from = after.map_or_else(String::new, |a| format!("{a}\0"));
        let from = from.as_str().max(prefix);
        let leaves = match &*self.load(root).await? {
            Node::Leaf(_) => vec![root],
            Node::Inner { .. } => {
                self.leaves_from(root, prefix, from, limit.saturating_add(1))
                    .await?
            }
        };
        let mut out = Vec::new();
        for batch in leaves.chunks(FETCH_CONCURRENCY) {
            for n in self.load_many(batch.to_vec()).await? {
                let Node::Leaf(entries) = &*n else {
                    return Err(Error::corrupt(root.to_string(), "expected leaf"));
                };
                for (k, e) in &entries[entries.partition_point(|(k, _)| k.as_str() < from)..] {
                    if !k.starts_with(prefix) {
                        return Ok((out, false));
                    }
                    if out.len() == limit {
                        return Ok((out, true));
                    }
                    out.push((k.clone(), e.clone()));
                }
            }
        }
        Ok((out, false))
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

#[cfg(test)]
mod tests {
    //! Reads the public tests can't reach: every node of a tree, corrupt
    //! shapes, and a listing resumed before its directory (#348).

    use std::collections::BTreeMap;
    use std::sync::Arc;

    use futures::TryStreamExt;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    use super::super::{Child, ChildRef, Node, TreeConfig, Trees};
    use crate::entry::Entry;
    use crate::error::Error;
    use crate::store::Store;

    /// Small targets, so a few hundred keys make three or more levels.
    const SMALL: TreeConfig = TreeConfig {
        leaf_target: 8,
        inner_target: 4,
    };

    fn entry(i: u64) -> Entry {
        Entry {
            address: format!("data/{i}"),
            size: i,
            checksum: format!("{i:064x}"),
            content_type: None,
            mtime_ms: 0,
            metadata: BTreeMap::new(),
        }
    }

    fn trees() -> (Arc<InMemory>, Trees) {
        let raw = Arc::new(InMemory::new());
        let store = Store::new(raw.clone(), "");
        (raw, Trees::with_cache(store, SMALL, crate::Cache::new(0)))
    }

    fn entries(n: u64) -> Vec<(String, Entry)> {
        (0..n).map(|i| (format!("f{i:05}"), entry(i))).collect()
    }

    /// One leaf node holding `n` entries (chunking would split it).
    async fn leaf(t: &Trees, n: u64) -> crate::id::TreeId {
        t.io().write(Node::Leaf(entries(n))).await.unwrap()
    }

    async fn stored_nodes(raw: &InMemory) -> usize {
        raw.list(Some(&"_ledge/nodes".into()))
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .len()
    }

    #[tokio::test]
    async fn node_ids_are_every_node_of_the_tree() {
        let (raw, t) = trees();
        let root = t.build(entries(600)).await.unwrap();
        let Node::Inner { level, .. } = &*t.load(root).await.unwrap() else {
            panic!("600 keys make an inner root");
        };
        assert!(*level >= 2, "a tree with inner levels below the root");
        let ids = t.node_ids(root).await.unwrap();
        assert!(ids.contains(&root));
        assert_eq!(ids.len(), stored_nodes(&raw).await, "one store, one tree");
        for leaf in t.leaf_refs(root).await.unwrap() {
            assert!(ids.contains(&leaf.id));
        }

        // A single leaf is its own only node.
        let small = leaf(&t, 3).await;
        assert_eq!(t.node_ids(small).await.unwrap().len(), 1);
    }

    /// An inner node above level 1 whose child is a leaf.
    #[tokio::test]
    async fn an_unbalanced_tree_is_reported_as_corrupt() {
        let (_, t) = trees();
        let leaf = leaf(&t, 3).await;
        let io = t.io();
        let mid = io
            .write(Node::Inner {
                level: 1,
                children: vec![ChildRef {
                    last_key: "f00002".into(),
                    id: leaf,
                    count: 3,
                }],
            })
            .await
            .unwrap();
        let root = io
            .write(Node::Inner {
                level: 2,
                children: vec![
                    ChildRef {
                        last_key: "f00002".into(),
                        id: leaf,
                        count: 3,
                    },
                    ChildRef {
                        last_key: "f00003".into(),
                        id: mid,
                        count: 3,
                    },
                ],
            })
            .await
            .unwrap();
        let e = t.leaf_refs(root).await.unwrap_err();
        assert!(
            matches!(&e, Error::Corrupt { reason, .. } if reason == "unbalanced tree"),
            "{e}"
        );
    }

    /// A level-1 node whose child is not a leaf.
    #[tokio::test]
    async fn an_inner_node_where_a_leaf_belongs_is_reported_as_corrupt() {
        let (_, t) = trees();
        let leaf = leaf(&t, 3).await;
        let io = t.io();
        let below = io
            .write(Node::Inner {
                level: 1,
                children: vec![ChildRef {
                    last_key: "f00002".into(),
                    id: leaf,
                    count: 3,
                }],
            })
            .await
            .unwrap();
        let root = io
            .write(Node::Inner {
                level: 1,
                children: vec![ChildRef {
                    last_key: "f00002".into(),
                    id: below,
                    count: 3,
                }],
            })
            .await
            .unwrap();
        for e in [
            t.scan(root, "").await.unwrap_err(),
            t.children(root, "", None, 10).await.unwrap_err(),
        ] {
            assert!(
                matches!(&e, Error::Corrupt { reason, .. } if reason == "expected leaf"),
                "{e}"
            );
        }
    }

    #[tokio::test]
    async fn a_listing_resumed_before_its_directory_starts_at_the_directory() {
        let (_, t) = trees();
        let root = t
            .build(vec![
                ("a.csv".into(), entry(1)),
                ("b/1.csv".into(), entry(2)),
                ("b/c/2.csv".into(), entry(3)),
                ("d.csv".into(), entry(4)),
            ])
            .await
            .unwrap();
        let (got, more) = t.children(root, "b/", Some("a.csv"), 10).await.unwrap();
        assert!(!more);
        assert_eq!(
            got,
            vec![
                Child::File("b/1.csv".into(), entry(2)),
                Child::Dir("b/c/".into())
            ]
        );
        // Looking up a key past the last one finds nothing.
        assert_eq!(t.get(root, "zzz").await.unwrap(), None);
    }
}
