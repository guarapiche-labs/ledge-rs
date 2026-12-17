//! Entries: what a path points to.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::encoding::{Reader, Writer};
use crate::error::Result;

/// Metadata of one object version at a path.
///
/// The bytes live at [`Entry::address`] in the repository's storage
/// namespace, written once and never modified.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Physical key of the data, relative to the storage namespace.
    pub address: String,
    /// Size in bytes.
    pub size: u64,
    /// Content checksum (hex BLAKE3 when the bytes passed through ledge).
    pub checksum: String,
    /// MIME type, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Last modification time, Unix milliseconds.
    pub mtime_ms: i64,
    /// User metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

impl Entry {
    /// Identity used by diff and merge: two entries are "the same version"
    /// iff their identities are equal.
    ///
    /// Covers content (checksum, size), content type and user metadata, but
    /// not the physical address or mtime: uploading identical bytes twice is
    /// not a change, and two branches that wrote identical bytes to the same
    /// path did not conflict.
    #[must_use]
    pub fn identity(&self) -> [u8; 32] {
        let mut w = Writer::default();
        w.str(&self.checksum);
        w.varint(self.size);
        w.str(self.content_type.as_deref().unwrap_or(""));
        w.varint(self.metadata.len() as u64);
        for (k, v) in &self.metadata {
            w.str(k);
            w.str(v);
        }
        *blake3::hash(&w.into_inner()).as_bytes()
    }

    /// `true` if `self` and `other` are the same version (see [`Entry::identity`]).
    #[must_use]
    pub fn same_as(&self, other: &Entry) -> bool {
        self.identity() == other.identity()
    }

    pub(crate) fn encode(&self, w: &mut Writer) {
        w.str(&self.address);
        w.varint(self.size);
        w.str(&self.checksum);
        w.str(self.content_type.as_deref().unwrap_or(""));
        w.ivarint(self.mtime_ms);
        w.varint(self.metadata.len() as u64);
        for (k, v) in &self.metadata {
            w.str(k);
            w.str(v);
        }
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let address = r.string()?;
        let size = r.varint()?;
        let checksum = r.string()?;
        let content_type = Some(r.string()?).filter(|s| !s.is_empty());
        let mtime_ms = r.ivarint()?;
        let n = r.varint()?;
        let mut metadata = BTreeMap::new();
        for _ in 0..n {
            let k = r.string()?;
            metadata.insert(k, r.string()?);
        }
        Ok(Self {
            address,
            size,
            checksum,
            content_type,
            mtime_ms,
            metadata,
        })
    }
}
