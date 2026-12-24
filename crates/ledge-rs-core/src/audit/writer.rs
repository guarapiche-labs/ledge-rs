//! [`AuditWriter`]: batches of events, each sealed and chained, plus the replica manifest.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

use bytes::Bytes;

use crate::error::{Error, Result};
use crate::store::Store;

use super::format::{BatchSeal, StreamHead, StreamManifest};
use super::key::AuditKey;
use super::time::{format_utc_day, now_ms};
use super::{AUDIT_PREFIX, AUDIT_SCHEMA, CAS_ATTEMPTS, MANIFEST_KEY, MAX_BATCH_EVENTS};

#[derive(Debug, Default)]
pub(super) struct ChainState {
    seq: u64,
    prev_hash: Option<String>,
}

/// Buffered, MAC-chained audit batch writer for one server replica.
pub struct AuditWriter {
    store: Store,
    key: AuditKey,
    replica: String,
    pending: Mutex<Vec<String>>,
    chain: tokio::sync::Mutex<ChainState>,
    notify: tokio::sync::Notify,
}

impl fmt::Debug for AuditWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuditWriter")
            .field("replica", &self.replica)
            .finish_non_exhaustive()
    }
}

impl AuditWriter {
    /// Create a writer for `store` (scoped to the catalog/lake root) using `key`.
    /// When `replica` is `None`, generates a unique `<hostname>-<ulid>` stream id.
    #[must_use]
    pub fn new(store: Store, key: AuditKey, replica: Option<String>) -> Self {
        let replica = replica
            .filter(|s| !s.is_empty())
            .map_or_else(default_replica_id, |s| sanitize_segment(&s));
        Self {
            store,
            key,
            replica,
            pending: Mutex::new(Vec::new()),
            chain: tokio::sync::Mutex::new(ChainState::default()),
            notify: tokio::sync::Notify::new(),
        }
    }

    /// This writer's replica stream identifier.
    #[must_use]
    pub fn replica(&self) -> &str {
        &self.replica
    }

    /// Queue one serialized JSON event line (without newline) for storage.
    /// Never blocks on I/O; wakes the background flusher when the batch hits
    /// [`MAX_BATCH_EVENTS`].
    pub fn push_line(&self, line: String) {
        let wake = {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.push(line);
            guard.len() >= MAX_BATCH_EVENTS
        };
        if wake {
            self.notify.notify_one();
        }
    }

    /// Wait until [`MAX_BATCH_EVENTS`] are buffered (used by periodic flushers).
    pub async fn notified(&self) {
        self.notify.notified().await;
    }

    /// Number of buffered events awaiting flush.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Flush up to [`MAX_BATCH_EVENTS`] (and any remaining chunks) to storage,
    /// returning the storage keys written.
    ///
    /// # Errors
    /// Returns an error if storage I/O fails or if `_ledge/audit/streams.json`
    /// has an invalid MAC (refusing to overwrite a tampered manifest).
    pub async fn flush(&self) -> Result<Vec<String>> {
        let mut chain = self.chain.lock().await;
        let mut written = Vec::new();
        loop {
            let chunk: Vec<String> = {
                let mut guard = self
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.is_empty() {
                    break;
                }
                let take = guard.len().min(MAX_BATCH_EVENTS);
                guard.drain(..take).collect()
            };
            match self.write_one_batch(&mut chain, &chunk).await {
                Ok(key) => written.push(key),
                Err(e) => {
                    let mut guard = self
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut restored = chunk;
                    restored.append(&mut *guard);
                    *guard = restored;
                    return Err(e);
                }
            }
        }
        Ok(written)
    }

    async fn write_one_batch(&self, chain: &mut ChainState, lines: &[String]) -> Result<String> {
        let now = now_ms();
        let day = format_utc_day(now);
        let next_seq = chain.seq + 1;
        let key = format!("{AUDIT_PREFIX}/{day}/{}/{next_seq:012}.jsonl", self.replica);

        let mut payload = Vec::with_capacity(lines.len() * 160 + 256);
        for l in lines {
            payload.extend_from_slice(l.as_bytes());
            payload.push(b'\n');
        }
        let events_blake3 = blake3::hash(&payload).to_hex().to_string();
        let mut seal = BatchSeal {
            v: AUDIT_SCHEMA,
            kind: "seal".into(),
            day,
            replica: self.replica.clone(),
            seq: next_seq,
            events: lines.len(),
            prev: chain.prev_hash.clone(),
            events_blake3,
            mac: None,
        };
        seal.mac = Some(self.key.seal(&key, &seal.canonical_body()));
        let seal_line = serde_json::to_vec(&seal).expect("BatchSeal is serializable");
        payload.extend_from_slice(&seal_line);
        payload.push(b'\n');

        let bytes = Bytes::from(payload);
        let batch_hash = blake3::hash(&bytes).to_hex().to_string();
        if !self.store.put_if_absent(&key, bytes).await? {
            return Err(Error::Corrupt {
                key,
                reason: "audit batch key already exists".into(),
            });
        }
        chain.seq = next_seq;
        chain.prev_hash = Some(batch_hash.clone());
        self.record_stream_head(
            StreamHead {
                head_seq: next_seq,
                head_key: key.clone(),
                head_hash: batch_hash,
                updated_ms: now,
            },
            now,
        )
        .await?;
        Ok(key)
    }

    async fn record_stream_head(&self, head: StreamHead, now: i64) -> Result<()> {
        for _ in 0..CAS_ATTEMPTS {
            let current = self.store.get(MANIFEST_KEY).await?;
            let (mut manifest, version) = match current {
                None => (
                    StreamManifest {
                        v: AUDIT_SCHEMA,
                        streams: BTreeMap::new(),
                        mac: None,
                    },
                    None,
                ),
                Some((bytes, ver)) => {
                    let m: StreamManifest =
                        serde_json::from_slice(&bytes).map_err(|e| Error::Corrupt {
                            key: MANIFEST_KEY.into(),
                            reason: format!("invalid JSON in audit stream manifest: {e}"),
                        })?;
                    if !self
                        .key
                        .verify(MANIFEST_KEY, &m.canonical_body(), m.mac.as_deref())
                    {
                        return Err(Error::Corrupt {
                            key: MANIFEST_KEY.into(),
                            reason: "refusing to update audit stream manifest with invalid MAC"
                                .into(),
                        });
                    }
                    (m, Some(ver))
                }
            };
            let stale = manifest
                .streams
                .get(&self.replica)
                .is_some_and(|existing| existing.head_seq >= head.head_seq);
            if stale {
                return Ok(());
            }
            manifest.v = AUDIT_SCHEMA;
            let mut h = head.clone();
            h.updated_ms = now;
            manifest.streams.insert(self.replica.clone(), h);
            manifest.mac = None;
            manifest.mac = Some(self.key.seal(MANIFEST_KEY, &manifest.canonical_body()));
            let encoded =
                Bytes::from(serde_json::to_vec(&manifest).expect("StreamManifest is serializable"));
            let ok = match version {
                None => self.store.put_if_absent(MANIFEST_KEY, encoded).await?,
                Some(v) => self
                    .store
                    .put_if_match(MANIFEST_KEY, encoded, &v)
                    .await?
                    .is_some(),
            };
            if ok {
                return Ok(());
            }
        }
        Err(Error::ConcurrentUpdate(
            "audit stream manifest contended".into(),
        ))
    }
}

pub(super) fn default_replica_id() -> String {
    let id = ulid::Ulid::generate().to_string().to_ascii_lowercase();
    match std::env::var("HOSTNAME") {
        Ok(h) if !h.trim().is_empty() => format!("{}-{id}", sanitize_segment(h.trim())),
        _ => id,
    }
}

pub(super) fn sanitize_segment(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    if out.is_empty() {
        "replica".into()
    } else {
        out
    }
}
