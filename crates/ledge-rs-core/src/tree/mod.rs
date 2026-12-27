//! Committed metadata: a content-addressed prolly tree of `path -> Entry`.
//!
//! See `docs/design/0001-core-data-model.md` for the rationale. In short:
//!
//! - Entries are sorted by path (bytewise) and cut into **leaves**. A leaf
//!   ends right after any key whose salted hash falls below `MAX / target`,
//!   so boundaries depend on keys only, never on positions or history.
//! - Each level above is cut the same way over its children's last keys,
//!   with a per-level salt, until one root remains.
//! - Every node is stored once under its BLAKE3 hash, so trees that share
//!   entries share nodes, and two trees are equal iff their roots are equal.
//!
//! Consequences the design relies on (and tests check): the same set of
//! entries always yields the same root (history independence); changing `k`
//! entries rewrites about `k` leaves plus their ancestors; and a diff only
//! loads leaves that are not shared between the two trees.
//!
//! Layout: [`Trees`] and the public types are here; `node` encodes nodes
//! and cuts chunks, `io` reads and writes nodes and builds trees, `read`
//! looks up and lists, `apply` changes a tree, `diff` compares two, and
//! `batch` defers writes ([`TreeBatch`], design 0019).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::cache::Cache;
use crate::entry::Entry;
use crate::error::Result;
pub use crate::id::TreeId;
use crate::store::Store;

mod apply;
mod batch;
mod diff;
mod io;
mod node;
mod read;

pub use batch::TreeBatch;
use io::Io;
pub(crate) use node::node_key;
pub use node::{ChildRef, Node};

const FETCH_CONCURRENCY: usize = 32;
/// Concurrent node writes when a [`TreeBatch`] is flushed.
const WRITE_CONCURRENCY: usize = 64;

/// Chunking parameters. Fixed per repository: changing them changes every
/// tree's shape, so trees built with different parameters share nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeConfig {
    /// Average entries per leaf.
    pub leaf_target: u32,
    /// Average children per inner node.
    pub inner_target: u32,
}

impl Default for TreeConfig {
    fn default() -> Self {
        Self {
            leaf_target: 512,
            inner_target: 128,
        }
    }
}

/// One difference between two trees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// The path.
    pub path: String,
    /// Entry in the left/old tree, if any.
    pub left: Option<Entry>,
    /// Entry in the right/new tree, if any.
    pub right: Option<Entry>,
}

/// One child of a directory (see [`Trees::children`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Child {
    /// A file directly in the directory: full path and entry.
    File(String, Entry),
    /// A sub-directory: full path, ending in `/`.
    Dir(String),
}

impl Child {
    /// The full path (a directory's ends in `/`).
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Child::File(p, _) | Child::Dir(p) => p,
        }
    }
}

/// The smallest key after every key inside directory `dir` (which ends in
/// `/`): `a/b/` → `a/b0`, because `0` is the byte after `/`.
#[must_use]
pub fn after_dir(dir: &str) -> String {
    debug_assert!(dir.ends_with('/'));
    let mut s = dir[..dir.len() - 1].to_owned();
    s.push('0');
    s
}

/// The first key a listing resumes at after the cursor `after` (exclusive):
/// past the whole directory if `after` is one.
#[must_use]
pub fn resume_key(after: &str) -> String {
    if after.ends_with('/') {
        after_dir(after)
    } else {
        format!("{after}\0")
    }
}

/// Reads and writes trees in one repository. Nodes are immutable, so the
/// cache ([`Cache`]) never needs invalidation.
#[derive(Debug)]
pub struct Trees {
    store: Store,
    cfg: TreeConfig,
    cache: Cache,
    /// This handle's namespace in `cache` (a new one drops what was cached).
    ns: AtomicU64,
}

impl Trees {
    /// Tree access over `store` with chunking `cfg`.
    #[must_use]
    pub fn new(store: Store, cfg: TreeConfig) -> Self {
        Self::with_cache(store, cfg, Cache::global())
    }

    /// Tree access caching nodes in `cache`.
    #[must_use]
    pub fn with_cache(store: Store, cfg: TreeConfig, cache: Cache) -> Self {
        Self::with_namespace(store, cfg, cache, Cache::namespace())
    }

    /// Tree access caching nodes in `cache` under namespace `ns`, so a
    /// `Repository` can keep its nodes and commits in one namespace (#193).
    pub(crate) fn with_namespace(store: Store, cfg: TreeConfig, cache: Cache, ns: u64) -> Self {
        Self {
            store,
            cfg,
            cache,
            ns: AtomicU64::new(ns),
        }
    }

    /// This handle's current namespace in the cache.
    #[cfg(test)]
    pub(crate) fn namespace(&self) -> u64 {
        self.ns.load(Ordering::Relaxed)
    }

    /// Chunking parameters in use.
    #[must_use]
    pub fn config(&self) -> TreeConfig {
        self.cfg
    }

    fn cached(&self, id: &TreeId) -> Option<Arc<Node>> {
        self.cache.node(self.ns.load(Ordering::Relaxed), id)
    }

    fn remember(&self, id: TreeId, node: Arc<Node>) {
        self.cache
            .put_node(self.ns.load(Ordering::Relaxed), id, node);
    }

    /// Stop seeing cached nodes (experiments use this to measure cold
    /// reads). The old entries age out of the shared cache.
    pub fn clear_cache(&self) {
        self.ns.store(Cache::namespace(), Ordering::Relaxed);
    }

    /// Read a node from storage, bypassing the cache (for fsck): `Ok(None)`
    /// if missing, `Err(reason)` inside if the bytes don't hash to `id` or
    /// don't decode.
    pub(crate) async fn load_uncached(
        &self,
        id: TreeId,
    ) -> Result<Option<std::result::Result<Node, String>>> {
        let key = node_key(&id);
        let Some((bytes, _)) = self.store.get(&key).await? else {
            return Ok(None);
        };
        if blake3::hash(&bytes).as_bytes() != &id.0 {
            return Ok(Some(Err("content hash mismatch".into())));
        }
        Ok(Some(Node::decode(&bytes, &key).map_err(|e| e.to_string())))
    }

    /// Load one node.
    pub async fn load(&self, id: TreeId) -> Result<Arc<Node>> {
        self.io().load(id).await
    }

    /// The empty tree.
    pub async fn empty(&self) -> Result<TreeId> {
        self.io().empty().await
    }

    /// Build a tree from entries sorted by path with no duplicates.
    pub async fn build(&self, entries: Vec<(String, Entry)>) -> Result<TreeId> {
        self.io().build(entries).await
    }

    /// All leaf references of a tree, in key order (loads every inner node).
    pub async fn leaf_refs(&self, root: TreeId) -> Result<Vec<ChildRef>> {
        self.io().leaf_refs(root).await
    }

    /// Ids of every node in the tree (for experiments and garbage collection).
    pub async fn node_ids(&self, root: TreeId) -> Result<HashSet<TreeId>> {
        self.io().node_ids(root).await
    }

    /// Look up one path.
    pub async fn get(&self, root: TreeId, path: &str) -> Result<Option<Entry>> {
        self.io().get(root, path).await
    }

    /// All entries whose path starts with `prefix`, in order.
    pub async fn scan(&self, root: TreeId, prefix: &str) -> Result<Vec<(String, Entry)>> {
        self.io().scan(root, prefix).await
    }

    /// Entries whose path starts with `prefix`, in order, after `after`: at
    /// most `limit`. The flag says whether more follow. Reads the leaves it
    /// returns, and the inner nodes above them (design 0023).
    pub async fn scan_page(
        &self,
        root: TreeId,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<(String, Entry)>, bool)> {
        self.io().scan_page(root, prefix, after, limit).await
    }

    /// The children of directory `prefix` (`""` or ending in `/`): files
    /// directly in it and its sub-directories, in key order, starting after
    /// `after`. At most `limit`; the flag says whether more follow.
    ///
    /// A sub-directory costs one leaf read at most: after emitting `d/` the
    /// walk jumps to the first key past it ([`after_dir`]), skipping the
    /// leaves in between (design 0006).
    pub async fn children(
        &self,
        root: TreeId,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Child>, bool)> {
        self.io().children(root, prefix, after, limit).await
    }

    /// Apply changes (`None` = delete) to a tree, rewriting only the leaves
    /// they touch and the inner levels above them.
    ///
    /// A put whose entry has the same identity as the existing one keeps the
    /// existing entry, so no-op writes do not change the tree.
    ///
    /// The rewritten nodes, of every level, are stored in one concurrent
    /// round before it returns (#328): the change is built in a
    /// [`TreeBatch`] and flushed.
    pub async fn apply(
        &self,
        root: TreeId,
        changes: BTreeMap<String, Option<Entry>>,
    ) -> Result<TreeId> {
        let batch = self.batch();
        let root = batch.apply(root, changes).await?;
        batch.flush().await?;
        Ok(root)
    }

    /// Differences between two trees, in path order. Leaves present in both
    /// trees are skipped without being loaded.
    pub async fn diff(&self, left: TreeId, right: TreeId) -> Result<Vec<Change>> {
        self.io().diff(left, right).await
    }

    /// Differences between two trees, in path order, after `after`: at most
    /// `limit`. The flag says whether more follow. Loads the inner nodes, and
    /// the unshared leaves from `after` on, a few at a time (design 0023).
    pub async fn diff_page(
        &self,
        left: TreeId,
        right: TreeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Change>, bool)> {
        self.io().diff_page(left, right, after, limit).await
    }

    fn io(&self) -> Io<'_> {
        Io {
            trees: self,
            pending: None,
        }
    }

    async fn load_many(&self, ids: Vec<TreeId>) -> Result<Vec<Arc<Node>>> {
        self.io().load_many(ids).await
    }
}
