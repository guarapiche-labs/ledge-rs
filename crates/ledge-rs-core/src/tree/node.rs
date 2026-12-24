//! Tree nodes: their encoding, and where chunks end.

use crate::encoding::{Reader, Writer};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::TreeId;

const MAGIC: &[u8; 4] = b"LDT1";
const LEAF: u8 = 0;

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

/// `true` if a chunk at `level` ends right after `key`.
pub(super) fn is_boundary(level: u8, key: &str, target: u32) -> bool {
    let mut h = blake3::Hasher::new();
    h.update(&[level]);
    h.update(key.as_bytes());
    let x = u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().expect("8 bytes"));
    x < u64::MAX / u64::from(target.max(1))
}

/// Split `items` after every boundary key.
pub(super) fn chunk<T>(
    items: Vec<T>,
    key: impl Fn(&T) -> &str,
    level: u8,
    target: u32,
) -> Vec<Vec<T>> {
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
