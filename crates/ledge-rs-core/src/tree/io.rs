//! Node reads and writes, straight to storage or through a batch's overlay,
//! and building trees from sorted entries.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};

use super::batch::Pending;
use super::node::chunk;
use super::{ChildRef, FETCH_CONCURRENCY, Node, Trees, node_key};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::TreeId;

/// Where node reads and writes go: straight to storage, or, in a
/// [`TreeBatch`], to its overlay of nodes not yet stored (design 0019,
/// "Deferred node writes").
#[derive(Clone, Copy)]
pub(super) struct Io<'a> {
    pub(super) trees: &'a Trees,
    pub(super) pending: Option<&'a Pending>,
}

impl Io<'_> {
    /// Load one node: from the batch's overlay, the cache, or storage.
    pub(super) async fn load(&self, id: TreeId) -> Result<Arc<Node>> {
        if let Some(n) = self.pending.and_then(|p| p.get(&id)) {
            return Ok(n);
        }
        if let Some(n) = self.trees.cached(&id) {
            return Ok(n);
        }
        let key = node_key(&id);
        let (bytes, _) = self
            .trees
            .store
            .get(&key)
            .await?
            .ok_or_else(|| Error::NotFound(key.clone()))?;
        if blake3::hash(&bytes).as_bytes() != &id.0 {
            return Err(Error::corrupt(key, "content hash mismatch"));
        }
        let node = Arc::new(Node::decode(&bytes, &key)?);
        self.trees.remember(id, node.clone());
        Ok(node)
    }

    pub(super) async fn load_many(&self, ids: Vec<TreeId>) -> Result<Vec<Arc<Node>>> {
        futures::stream::iter(ids.into_iter().map(|id| self.load(id)))
            .buffered(FETCH_CONCURRENCY)
            .try_collect()
            .await
    }

    /// Store one node (skipped if already known), returning its id. In a
    /// batch, the node goes to the overlay instead, until the flush.
    pub(super) async fn write(&self, node: Node) -> Result<TreeId> {
        let bytes = node.encode();
        let id = TreeId::of(&bytes);
        if self
            .trees
            .cache
            .has_node(self.trees.ns.load(Ordering::Relaxed), &id)
        {
            return Ok(id); // cached nodes are stored nodes
        }
        if let Some(p) = self.pending {
            p.add(id, Bytes::from(bytes), Arc::new(node));
            return Ok(id);
        }
        // Create-only: an existing node with this hash has these exact bytes.
        self.trees
            .store
            .put_if_absent(&node_key(&id), Bytes::from(bytes))
            .await?;
        self.trees.remember(id, Arc::new(node));
        Ok(id)
    }

    pub(super) async fn write_leaves(
        &self,
        entries: Vec<(String, Entry)>,
    ) -> Result<Vec<ChildRef>> {
        let chunks = chunk(entries, |(k, _)| k, 0, self.trees.cfg.leaf_target);
        futures::stream::iter(chunks.into_iter().map(|c| async move {
            let last_key = c.last().expect("non-empty chunk").0.clone();
            let count = c.len() as u64;
            let id = self.write(Node::Leaf(c)).await?;
            Ok::<_, Error>(ChildRef {
                last_key,
                id,
                count,
            })
        }))
        .buffered(FETCH_CONCURRENCY)
        .try_collect()
        .await
    }

    pub(super) async fn build_from_leaf_refs(&self, refs: Vec<ChildRef>) -> Result<TreeId> {
        if refs.is_empty() {
            return self.write(Node::Leaf(Vec::new())).await;
        }
        let mut cur = refs;
        let mut level: u8 = 1;
        while cur.len() > 1 {
            let chunks = if level >= 60 {
                vec![cur] // unreachable in practice; guarantees termination
            } else {
                chunk(cur, |c| &c.last_key, level, self.trees.cfg.inner_target)
            };
            // A level's nodes are written concurrently, in order (#328).
            cur = futures::stream::iter(chunks.into_iter().map(|children| async move {
                let last_key = children.last().expect("non-empty").last_key.clone();
                let count = children.iter().map(|c| c.count).sum();
                let id = self.write(Node::Inner { level, children }).await?;
                Ok::<_, Error>(ChildRef {
                    last_key,
                    id,
                    count,
                })
            }))
            .buffered(FETCH_CONCURRENCY)
            .try_collect()
            .await?;
            level += 1;
        }
        Ok(cur.pop().expect("one root").id)
    }

    pub(super) async fn build(&self, entries: Vec<(String, Entry)>) -> Result<TreeId> {
        debug_assert!(
            entries.windows(2).all(|w| w[0].0 < w[1].0),
            "sorted, unique"
        );
        let refs = self.write_leaves(entries).await?;
        self.build_from_leaf_refs(refs).await
    }

    /// The empty tree.
    pub(super) async fn empty(&self) -> Result<TreeId> {
        self.write(Node::Leaf(Vec::new())).await
    }
}
