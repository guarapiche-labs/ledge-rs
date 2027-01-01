//! One byte-bounded cache for immutable metadata (tree nodes and commits),
//! shared by every repository in a process or [`Catalog`](crate::Catalog)
//! (#148).
//!
//! Nodes and commits are named by the BLAKE3 hash of their bytes and never
//! change, so cached values never need invalidation. What needs bounding is
//! memory: entries are weighed by their approximate **decoded** heap size
//! (not their encoded size), and eviction is incremental (`moka`'s `TinyLFU`
//! admission with LRU eviction) instead of dropping everything at a limit.
//!
//! Each repository handle reads through its own **namespace**, so a node
//! cached for one repository is never returned to another one. Content
//! addressing would make that safe for correctness, but it could hide a node
//! missing from the second repository's storage.

use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crate::entry::Entry;
use crate::id::{CommitId, TreeId};
use crate::model::Commit;
use crate::repo::compact::{CompactIndex, CompactSegmentRef};
use crate::tree::{ChildRef, Node};

pub(crate) type CompactEntries = Vec<(String, Option<Entry>)>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Node(u64, TreeId),
    Commit(u64, CommitId),
    CompactIndex(u64, String),
    CompactSegment(u64, [u8; 32]),
}

#[derive(Clone, Debug)]
enum Value {
    Node(Arc<Node>),
    Commit(Arc<Commit>),
    CompactIndex(Arc<CompactIndex>),
    CompactSegment(Arc<CompactEntries>),
}

/// Point-in-time numbers for monitoring (`ledge_cache_*` metrics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Configured budget, in bytes.
    pub max_bytes: u64,
    /// Approximate bytes held (decoded size).
    pub bytes: u64,
    /// Cached nodes and commits.
    pub entries: u64,
    /// Lookups answered from the cache.
    pub hits: u64,
    /// Lookups that went to storage.
    pub misses: u64,
}

/// A byte-bounded cache of tree nodes and commits. Cheap to clone (handles
/// share one cache).
#[derive(Clone)]
pub struct Cache {
    inner: moka::sync::Cache<Key, Value>,
    max_bytes: u64,
    hits: Arc<AtomicU64>,
    misses: Arc<AtomicU64>,
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

static NAMESPACES: AtomicU64 = AtomicU64::new(1);
static GLOBAL: OnceLock<Cache> = OnceLock::new();

impl Cache {
    /// The process-wide default budget: 256 MiB.
    pub const DEFAULT_BYTES: u64 = 256 << 20;

    /// A cache holding up to about `max_bytes` of decoded nodes and commits.
    #[must_use]
    pub fn new(max_bytes: u64) -> Self {
        let inner = moka::sync::Cache::builder()
            .max_capacity(max_bytes)
            .weigher(|_k: &Key, v: &Value| -> u32 {
                let w = match v {
                    Value::Node(n) => node_weight(n),
                    Value::Commit(c) => commit_weight(c),
                    Value::CompactIndex(i) => compact_index_weight(i),
                    Value::CompactSegment(s) => compact_segment_weight(s),
                };
                u32::try_from(w).unwrap_or(u32::MAX)
            })
            .build();
        Self {
            inner,
            max_bytes,
            hits: Arc::default(),
            misses: Arc::default(),
        }
    }

    /// The process-wide cache that repositories use unless given another
    /// one ([`RepoOptions::cache`](crate::RepoOptions::cache)). Its budget is
    /// [`Cache::DEFAULT_BYTES`], or the one set first with
    /// [`Cache::init_global`].
    pub fn global() -> Cache {
        GLOBAL
            .get_or_init(|| Cache::new(Self::DEFAULT_BYTES))
            .clone()
    }

    /// Set the process-wide cache's budget. Returns `false` (and changes
    /// nothing) if the global cache was already created.
    pub fn init_global(max_bytes: u64) -> bool {
        GLOBAL.set(Cache::new(max_bytes)).is_ok()
    }

    /// Current numbers. Size and entry counts are maintained in the
    /// background, so they lag writes slightly.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            max_bytes: self.max_bytes,
            bytes: self.inner.weighted_size(),
            entries: self.inner.entry_count(),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }

    /// Apply pending bookkeeping now (tests use this for exact stats).
    pub fn sync(&self) {
        self.inner.run_pending_tasks();
    }

    /// A fresh namespace for one repository handle.
    pub(crate) fn namespace() -> u64 {
        NAMESPACES.fetch_add(1, Ordering::Relaxed)
    }

    fn get(&self, key: &Key) -> Option<Value> {
        let v = self.inner.get(key);
        let counter = if v.is_some() {
            &self.hits
        } else {
            &self.misses
        };
        counter.fetch_add(1, Ordering::Relaxed);
        v
    }

    pub(crate) fn node(&self, ns: u64, id: &TreeId) -> Option<Arc<Node>> {
        match self.get(&Key::Node(ns, *id)) {
            Some(Value::Node(n)) => Some(n),
            _ => None,
        }
    }

    /// Whether a node is cached, without counting a hit or miss (writers
    /// use this to skip re-uploading a node they just wrote or read).
    pub(crate) fn has_node(&self, ns: u64, id: &TreeId) -> bool {
        self.inner.contains_key(&Key::Node(ns, *id))
    }

    pub(crate) fn put_node(&self, ns: u64, id: TreeId, node: Arc<Node>) {
        self.inner.insert(Key::Node(ns, id), Value::Node(node));
    }

    pub(crate) fn commit(&self, ns: u64, id: &CommitId) -> Option<Arc<Commit>> {
        match self.get(&Key::Commit(ns, *id)) {
            Some(Value::Commit(c)) => Some(c),
            _ => None,
        }
    }

    pub(crate) fn put_commit(&self, ns: u64, id: CommitId, commit: Arc<Commit>) {
        self.inner
            .insert(Key::Commit(ns, id), Value::Commit(commit));
    }

    pub(crate) fn compact_index(&self, ns: u64, key: &str) -> Option<Arc<CompactIndex>> {
        match self.get(&Key::CompactIndex(ns, key.to_owned())) {
            Some(Value::CompactIndex(i)) => Some(i),
            _ => None,
        }
    }

    pub(crate) fn put_compact_index(&self, ns: u64, key: String, index: Arc<CompactIndex>) {
        self.inner
            .insert(Key::CompactIndex(ns, key), Value::CompactIndex(index));
    }

    pub(crate) fn compact_segment(&self, ns: u64, hash: &[u8; 32]) -> Option<Arc<CompactEntries>> {
        match self.get(&Key::CompactSegment(ns, *hash)) {
            Some(Value::CompactSegment(s)) => Some(s),
            _ => None,
        }
    }

    pub(crate) fn put_compact_segment(&self, ns: u64, hash: [u8; 32], seg: Arc<CompactEntries>) {
        self.inner
            .insert(Key::CompactSegment(ns, hash), Value::CompactSegment(seg));
    }
}

/// Fixed cost per cached value: the key, the map slot and `Arc` header.
const ENTRY_OVERHEAD: usize = 96;

fn map_weight(m: &std::collections::BTreeMap<String, String>) -> usize {
    // BTreeMap nodes hold keys and values inline; count the heap strings plus slots.
    m.iter()
        .map(|(k, v)| k.len() + v.len() + 2 * size_of::<String>())
        .sum()
}

fn entry_weight(e: &Entry) -> usize {
    size_of::<Entry>()
        + e.address.len()
        + e.checksum.len()
        + e.content_type.as_ref().map_or(0, String::len)
        + map_weight(&e.metadata)
}

fn node_weight(n: &Node) -> usize {
    ENTRY_OVERHEAD
        + size_of::<Node>()
        + match n {
            Node::Leaf(entries) => entries
                .iter()
                .map(|(k, e)| size_of::<String>() + k.len() + entry_weight(e))
                .sum::<usize>(),
            Node::Inner { children, .. } => children
                .iter()
                .map(|c| size_of::<ChildRef>() + c.last_key.len())
                .sum(),
        }
}

fn commit_weight(c: &Commit) -> usize {
    ENTRY_OVERHEAD
        + size_of::<Commit>()
        + c.parents.len() * size_of::<CommitId>()
        + c.message.len()
        + c.committer.len()
        + c.author.as_ref().map_or(0, String::len)
        + map_weight(&c.metadata)
        + c.signature.as_ref().map_or(0, |_| 160)
}

fn compact_index_weight(i: &CompactIndex) -> usize {
    ENTRY_OVERHEAD
        + size_of::<CompactIndex>()
        + i.segments
            .iter()
            .map(|s| {
                size_of::<CompactSegmentRef>()
                    + s.key.len()
                    + s.first.len()
                    + s.last.len()
                    + s.blake3.len()
            })
            .sum::<usize>()
}

fn compact_segment_weight(entries: &CompactEntries) -> usize {
    ENTRY_OVERHEAD
        + entries
            .iter()
            .map(|(k, e)| {
                size_of::<String>()
                    + k.len()
                    + size_of::<Option<Entry>>()
                    + e.as_ref().map_or(0, entry_weight)
            })
            .sum::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(n: usize, pad: usize) -> Node {
        Node::Leaf(
            (0..n)
                .map(|i| {
                    (
                        format!("path/{i:08}{}", "x".repeat(pad)),
                        Entry {
                            address: format!("data/ab/{i:026}"),
                            size: 1,
                            checksum: "0".repeat(64),
                            content_type: None,
                            mtime_ms: 0,
                            metadata: std::collections::BTreeMap::new(),
                        },
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn weight_follows_decoded_size() {
        let small = node_weight(&leaf(10, 0));
        let big = node_weight(&leaf(1000, 0));
        assert!(big > 90 * small, "{small} vs {big}");
        // each entry costs at least its strings plus the struct itself
        assert!(big >= 1000 * (size_of::<Entry>() + 26 + 64 + 13));
    }

    #[test]
    fn stays_within_budget_and_evicts_incrementally() {
        let budget = 2 << 20;
        let c = Cache::new(budget);
        let ns = Cache::namespace();
        let node = Arc::new(leaf(100, 0));
        let w = node_weight(&node) as u64;
        let n = 3 * budget / w; // three budgets' worth
        for i in 0..n {
            c.put_node(
                ns,
                TreeId(*blake3::hash(&i.to_le_bytes()).as_bytes()),
                node.clone(),
            );
        }
        c.sync();
        let s = c.stats();
        assert!(s.bytes <= budget, "{s:?}");
        // incremental: most of a budget's worth is still cached, not zero
        assert!(s.bytes >= budget / 2, "{s:?}");
    }

    #[test]
    fn namespaces_are_isolated() {
        let c = Cache::new(1 << 20);
        let (a, b) = (Cache::namespace(), Cache::namespace());
        let id = TreeId([7; 32]);
        c.put_node(a, id, Arc::new(leaf(1, 0)));
        assert!(c.node(a, &id).is_some());
        assert!(c.node(b, &id).is_none());
        let s = c.stats();
        assert_eq!((s.hits, s.misses), (1, 1));
    }
}
