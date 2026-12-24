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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};

use crate::cache::Cache;
use crate::encoding::{Reader, Writer};
use crate::entry::Entry;
use crate::error::{Error, Result};
pub use crate::id::TreeId;
use crate::store::Store;

const MAGIC: &[u8; 4] = b"LDT1";
const LEAF: u8 = 0;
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

/// Reference from an inner node to a child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildRef {
    /// Largest key in the child's subtree.
    pub last_key: String,
    /// The child node.
    pub id: TreeId,
    /// Number of entries in the child's subtree.
    pub count: u64,
}

/// A decoded tree node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    /// Level 0: sorted entries.
    Leaf(Vec<(String, Entry)>),
    /// Level >= 1: sorted children.
    Inner {
        /// Height above the leaves (1 = children are leaves).
        level: u8,
        /// Children in key order.
        children: Vec<ChildRef>,
    },
}

impl Node {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.raw(MAGIC);
        match self {
            Node::Leaf(entries) => {
                w.raw(&[LEAF]);
                w.varint(entries.len() as u64);
                for (k, e) in entries {
                    w.str(k);
                    e.encode(&mut w);
                }
            }
            Node::Inner { level, children } => {
                w.raw(&[*level]);
                w.varint(children.len() as u64);
                for c in children {
                    w.str(&c.last_key);
                    w.raw(&c.id.0);
                    w.varint(c.count);
                }
            }
        }
        w.into_inner()
    }

    pub(crate) fn decode(buf: &[u8], key: &str) -> Result<Self> {
        let mut r = Reader::new(buf, key);
        if r.raw(4)? != MAGIC {
            return Err(Error::corrupt(key, "bad node magic"));
        }
        let level = r.u8()?;
        let n = r.varint()?;
        let node = if level == LEAF {
            let mut entries = Vec::with_capacity(n.min(1 << 20) as usize);
            for _ in 0..n {
                let k = r.string()?;
                entries.push((k, Entry::decode(&mut r)?));
            }
            Node::Leaf(entries)
        } else {
            let mut children = Vec::with_capacity(n.min(1 << 20) as usize);
            for _ in 0..n {
                let last_key = r.string()?;
                let id = TreeId(r.raw(32)?.try_into().expect("32 bytes"));
                children.push(ChildRef {
                    last_key,
                    id,
                    count: r.varint()?,
                });
            }
            Node::Inner { level, children }
        };
        if !r.is_empty() {
            return Err(Error::corrupt(key, "trailing bytes"));
        }
        Ok(node)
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

/// `true` if a chunk at `level` ends right after `key`.
fn is_boundary(level: u8, key: &str, target: u32) -> bool {
    let mut h = blake3::Hasher::new();
    h.update(&[level]);
    h.update(key.as_bytes());
    let x = u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().expect("8 bytes"));
    x < u64::MAX / u64::from(target.max(1))
}

/// Split `items` after every boundary key.
fn chunk<T>(items: Vec<T>, key: impl Fn(&T) -> &str, level: u8, target: u32) -> Vec<Vec<T>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for item in items {
        let cut = is_boundary(level, key(&item), target);
        cur.push(item);
        if cut {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub(crate) fn node_key(id: &TreeId) -> String {
    format!("_ledge/nodes/{id}")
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
    pub async fn apply(
        &self,
        root: TreeId,
        changes: BTreeMap<String, Option<Entry>>,
    ) -> Result<TreeId> {
        self.io().apply(root, changes).await
    }

    /// Differences between two trees, in path order. Leaves present in both
    /// trees are skipped without being loaded.
    pub async fn diff(&self, left: TreeId, right: TreeId) -> Result<Vec<Change>> {
        self.io().diff(left, right).await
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

/// Nodes a [`TreeBatch`] built and hasn't stored yet.
#[derive(Debug, Default)]
struct Pending {
    nodes: std::sync::Mutex<HashMap<TreeId, (Bytes, Arc<Node>)>>,
}

impl Pending {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<TreeId, (Bytes, Arc<Node>)>> {
        self.nodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn get(&self, id: &TreeId) -> Option<Arc<Node>> {
        self.lock().get(id).map(|(_, n)| n.clone())
    }
    fn add(&self, id: TreeId, bytes: Bytes, node: Arc<Node>) {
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

/// Where node reads and writes go: straight to storage, or, in a
/// [`TreeBatch`], to its overlay of nodes not yet stored (design 0019,
/// "Deferred node writes").
#[derive(Clone, Copy)]
struct Io<'a> {
    trees: &'a Trees,
    pending: Option<&'a Pending>,
}

impl Io<'_> {
    /// Load one node: from the batch's overlay, the cache, or storage.
    async fn load(&self, id: TreeId) -> Result<Arc<Node>> {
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

    async fn load_many(&self, ids: Vec<TreeId>) -> Result<Vec<Arc<Node>>> {
        futures::stream::iter(ids.into_iter().map(|id| self.load(id)))
            .buffered(FETCH_CONCURRENCY)
            .try_collect()
            .await
    }

    /// Store one node (skipped if already known), returning its id. In a
    /// batch, the node goes to the overlay instead, until the flush.
    async fn write(&self, node: Node) -> Result<TreeId> {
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

    async fn write_leaves(&self, entries: Vec<(String, Entry)>) -> Result<Vec<ChildRef>> {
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

    async fn build_from_leaf_refs(&self, refs: Vec<ChildRef>) -> Result<TreeId> {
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
            let mut next = Vec::with_capacity(chunks.len());
            for children in chunks {
                let last_key = children.last().expect("non-empty").last_key.clone();
                let count = children.iter().map(|c| c.count).sum();
                let id = self.write(Node::Inner { level, children }).await?;
                next.push(ChildRef {
                    last_key,
                    id,
                    count,
                });
            }
            cur = next;
            level += 1;
        }
        Ok(cur.pop().expect("one root").id)
    }

    async fn build(&self, entries: Vec<(String, Entry)>) -> Result<TreeId> {
        debug_assert!(
            entries.windows(2).all(|w| w[0].0 < w[1].0),
            "sorted, unique"
        );
        let refs = self.write_leaves(entries).await?;
        self.build_from_leaf_refs(refs).await
    }

    /// The empty tree.
    async fn empty(&self) -> Result<TreeId> {
        self.write(Node::Leaf(Vec::new())).await
    }

    /// All leaf references of a tree, in key order (loads every inner node).
    async fn leaf_refs(&self, root: TreeId) -> Result<Vec<ChildRef>> {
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
    async fn node_ids(&self, root: TreeId) -> Result<HashSet<TreeId>> {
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
    async fn get(&self, root: TreeId, path: &str) -> Result<Option<Entry>> {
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
    async fn scan(&self, root: TreeId, prefix: &str) -> Result<Vec<(String, Entry)>> {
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
    async fn children(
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

    /// Apply changes (`None` = delete) to a tree, rewriting only the leaves
    /// they touch and the inner levels above them.
    ///
    /// A put whose entry has the same identity as the existing one keeps the
    /// existing entry, so no-op writes do not change the tree.
    async fn apply(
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
                let node = self.load(refs[i].id).await?;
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

    /// Differences between two trees, in path order. Leaves present in both
    /// trees are skipped without being loaded.
    async fn diff(&self, left: TreeId, right: TreeId) -> Result<Vec<Change>> {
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
