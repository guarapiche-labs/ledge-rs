//! Deferred node writes (design 0019): [`TreeBatch`].

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};

use super::{Change, Io, Node, Trees, WRITE_CONCURRENCY, node_key};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::TreeId;

/// Nodes a [`TreeBatch`] built and hasn't stored yet.
#[derive(Debug, Default)]
pub(super) struct Pending {
    nodes: std::sync::Mutex<HashMap<TreeId, (Bytes, Arc<Node>)>>,
}

impl Pending {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<TreeId, (Bytes, Arc<Node>)>> {
        self.nodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(super) fn get(&self, id: &TreeId) -> Option<Arc<Node>> {
        self.lock().get(id).map(|(_, n)| n.clone())
    }
    pub(super) fn add(&self, id: TreeId, bytes: Bytes, node: Arc<Node>) {
        self.lock().entry(id).or_insert((bytes, node));
    }
}

/// Builds trees in memory and stores all their new nodes at once
/// ([`TreeBatch::flush`]), instead of one storage round trip per tree level
/// and per applied change set (design 0019, "Deferred node writes").
///
/// Trees built in a batch can be read and changed further in the same
/// batch ([`get`](Self::get), [`apply`](Self::apply), [`diff`](Self::diff)),
/// so a chain of changes (`T₁ = apply(T₀, Δ₁)`, `T₂ = apply(T₁, Δ₂)`, ...)
/// costs no writes until the flush. Nothing is stored before it: a root is
/// readable by others only after `flush` returns. The pending nodes are
/// held in memory, outside the byte-bounded cache, so none is lost.
#[derive(Debug)]
pub struct TreeBatch<'a> {
    trees: &'a Trees,
    pending: Pending,
}

impl Trees {
    /// Start a batch of tree changes stored together.
    #[must_use]
    pub fn batch(&self) -> TreeBatch<'_> {
        TreeBatch {
            trees: self,
            pending: Pending::default(),
        }
    }
}

impl TreeBatch<'_> {
    fn io(&self) -> Io<'_> {
        Io {
            trees: self.trees,
            pending: Some(&self.pending),
        }
    }

    /// Like [`Trees::apply`], storing nothing until [`flush`](Self::flush).
    /// `root` may be a stored tree or one built in this batch.
    pub async fn apply(
        &self,
        root: TreeId,
        changes: BTreeMap<String, Option<Entry>>,
    ) -> Result<TreeId> {
        self.io().apply(root, changes).await
    }

    /// Like [`Trees::get`], also on trees built in this batch.
    pub async fn get(&self, root: TreeId, path: &str) -> Result<Option<Entry>> {
        self.io().get(root, path).await
    }

    /// Like [`Trees::diff`], also on trees built in this batch.
    pub async fn diff(&self, left: TreeId, right: TreeId) -> Result<Vec<Change>> {
        self.io().diff(left, right).await
    }

    /// Nodes built and not stored yet.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.pending.lock().len()
    }

    /// Store every pending node, concurrently, and add them to the cache.
    /// Returns how many were stored. On an error, some nodes may be stored
    /// and others not; none of the batch's roots may then be published.
    pub async fn flush(self) -> Result<usize> {
        let nodes: Vec<_> = std::mem::take(&mut *self.pending.lock())
            .into_iter()
            .collect();
        let n = nodes.len();
        let trees = self.trees;
        futures::stream::iter(nodes.into_iter().map(|(id, (bytes, node))| async move {
            // Create-only: an existing node with this hash has these exact bytes.
            trees.store.put_if_absent(&node_key(&id), bytes).await?;
            trees.remember(id, node);
            Ok::<_, Error>(())
        }))
        .buffer_unordered(WRITE_CONCURRENCY)
        .try_collect::<()>()
        .await?;
        Ok(n)
    }
}
