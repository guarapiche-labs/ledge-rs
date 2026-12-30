//! The audit log's stored records: batch seals, stream heads, the manifest, and batch keys.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::HEADS_PREFIX;

/// Trailing seal line of each `_ledge/audit/<day>/<replica>/<seq>.jsonl` batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BatchSeal {
    pub(super) v: u32,
    pub(super) kind: String,
    pub(super) day: String,
    pub(super) replica: String,
    pub(super) seq: u64,
    pub(super) events: usize,
    pub(super) prev: Option<String>,
    pub(super) events_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mac: Option<String>,
}

impl BatchSeal {
    pub(super) fn canonical_body(&self) -> Vec<u8> {
        let mut unsealed = self.clone();
        unsealed.mac = None;
        serde_json::to_vec(&unsealed).expect("BatchSeal is serializable")
    }
}

/// Recorded head of one replica's audit stream in `_ledge/audit/streams.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamHead {
    /// Highest sequence number written by this replica.
    pub head_seq: u64,
    /// Relative storage key of that head batch.
    pub head_key: String,
    /// Hex BLAKE3 digest of the entire head batch object.
    pub head_hash: String,
    /// Unix milliseconds when this head was recorded.
    pub updated_ms: i64,
}

/// MAC-sealed per-replica stream head (`_ledge/audit-heads/<replica>.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HeadFile {
    #[serde(flatten)]
    pub(super) head: StreamHead,
    /// Keyed BLAKE3 MAC bound to `_ledge/audit-heads/<replica>.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mac: Option<String>,
}

impl HeadFile {
    pub(super) fn canonical_body(&self) -> Vec<u8> {
        serde_json::to_vec(&self.head).expect("StreamHead is serializable")
    }
}

pub(super) fn head_file_key(replica: &str) -> String {
    format!("{HEADS_PREFIX}/{replica}.json")
}

pub(super) fn parse_head_key(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("_ledge/audit-heads/")?;
    let replica = rest.strip_suffix(".json")?;
    (!replica.is_empty() && !replica.contains('/')).then_some(replica)
}

pub(super) fn is_registration(head: &StreamHead) -> bool {
    head.head_seq == 0 && head.head_key.starts_with("_ledge/audit-heads/")
}

/// MAC-sealed manifest of all replica audit streams (`_ledge/audit/streams.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamManifest {
    /// Schema version ([`AUDIT_SCHEMA`](super::AUDIT_SCHEMA)).
    pub v: u32,
    /// Active and historical replica stream heads, keyed by replica id.
    pub streams: BTreeMap<String, StreamHead>,
    /// Keyed BLAKE3 MAC bound to `_ledge/audit/streams.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
}

impl StreamManifest {
    pub(super) fn canonical_body(&self) -> Vec<u8> {
        let mut unsealed = self.clone();
        unsealed.mac = None;
        serde_json::to_vec(&unsealed).expect("StreamManifest is serializable")
    }
}

pub(super) fn split_events_and_seal(trimmed: &str) -> Option<(&str, &str)> {
    let idx = trimmed.rfind('\n')?;
    Some((&trimmed[..idx], &trimmed[idx + 1..]))
}

pub(super) fn parse_batch_key(key: &str) -> Option<(&str, &str, u64)> {
    let rest = key.strip_prefix("_ledge/audit/")?;
    let mut parts = rest.split('/');
    let day = parts.next()?;
    let replica = parts.next()?;
    let file = parts.next()?;
    if parts.next().is_some() || day.len() != 10 || replica.is_empty() {
        return None;
    }
    let seq_str = file.strip_suffix(".jsonl")?;
    if seq_str.is_empty() || !seq_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seq: u64 = seq_str.parse().ok()?;
    (seq > 0).then_some((day, replica, seq))
}
