//! [`AuditWriter`]: batches of events, each sealed and chained, plus the replica manifest.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;

use crate::error::{Error, Result};
use crate::store::Store;

use super::format::{BatchSeal, HeadFile, StreamHead, StreamManifest, head_file_key};
use super::key::AuditKey;
use super::time::{format_utc_day, now_ms};
use super::{AUDIT_PREFIX, AUDIT_SCHEMA, CAS_ATTEMPTS, MANIFEST_KEY, MAX_BATCH_EVENTS};

#[derive(Debug, Default)]
pub(super) struct ChainState {
    seq: u64,
    prev_hash: Option<String>,
    /// A sealed batch whose put failed: retried as it is, same key and
    /// bytes, because the failed put may have been applied (#362).
    unstored: Option<Sealed>,
    /// The head of a stored batch whose `_ledge/audit-heads/<replica>.json`
    /// write failed (W1).
    unrecorded_head: Option<StreamHead>,
    /// Whether this replica has been registered in `_ledge/audit/streams.json`
    /// (W2, once per replica lifetime; #191).
    registered: bool,
}

/// A batch, sealed onto the chain: its key, bytes and hash.
#[derive(Debug)]
pub(super) struct Sealed {
    key: String,
    bytes: Bytes,
    hash: String,
    seq: u64,
    events: usize,
    time_ms: i64,
}

/// Buffered, MAC-chained audit batch writer for one server replica.
pub struct AuditWriter {
    store: Store,
    key: AuditKey,
    replica: String,
    pending: Mutex<Vec<String>>,
    /// Events of [`ChainState::unstored`], for [`AuditWriter::pending_len`].
    unstored_events: AtomicUsize,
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
            unstored_events: AtomicUsize::new(0),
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

    /// Number of buffered events awaiting flush (a batch whose write failed
    /// included).
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
            + self.unstored_events.load(Ordering::Relaxed)
    }

    /// Flush up to [`MAX_BATCH_EVENTS`] (and any remaining chunks) to storage,
    /// returning the storage keys written.
    ///
    /// A failed flush loses nothing and writes nothing twice (#362): a batch
    /// whose put failed is retried first, unchanged; a stored batch whose
    /// head file missed its write is written next (W1); and a replica not yet
    /// registered in `_ledge/audit/streams.json` registers before sealing more
    /// batches (W2, #191).
    ///
    /// # Errors
    /// Returns an error if storage I/O fails or if `_ledge/audit/streams.json`
    /// has an invalid MAC (refusing to overwrite a tampered manifest).
    pub async fn flush(&self) -> Result<Vec<String>> {
        let mut chain = self.chain.lock().await;
        let mut written = Vec::new();
        if let Some(sealed) = chain.unstored.take() {
            written.push(self.store_batch(&mut chain, sealed).await?);
        }
        if let Some(head) = chain.unrecorded_head.take() {
            self.record_head(&mut chain, head).await?;
        }
        if chain.seq > 0 && !chain.registered {
            self.ensure_registered(&mut chain, now_ms()).await?;
        }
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
            let sealed = self.seal(&chain, &chunk);
            written.push(self.store_batch(&mut chain, sealed).await?);
        }
        Ok(written)
    }

    /// Seal `lines` as the chain's next batch.
    fn seal(&self, chain: &ChainState, lines: &[String]) -> Sealed {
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
        Sealed {
            hash: blake3::hash(&bytes).to_hex().to_string(),
            key,
            bytes,
            seq: next_seq,
            events: lines.len(),
            time_ms: now,
        }
    }

    /// Store a sealed batch and move the chain past it, then record its head.
    /// If the put fails, the batch is kept for the next flush.
    async fn store_batch(&self, chain: &mut ChainState, sealed: Sealed) -> Result<String> {
        match self.put_batch(&sealed).await {
            Ok(()) => self.unstored_events.store(0, Ordering::Relaxed),
            Err(e) => {
                self.unstored_events.store(sealed.events, Ordering::Relaxed);
                chain.unstored = Some(sealed);
                return Err(e);
            }
        }
        chain.seq = sealed.seq;
        chain.prev_hash = Some(sealed.hash.clone());
        let head = StreamHead {
            head_seq: sealed.seq,
            head_key: sealed.key.clone(),
            head_hash: sealed.hash,
            updated_ms: sealed.time_ms,
        };
        self.record_head(chain, head).await?;
        Ok(sealed.key)
    }

    /// Create the batch's object. A key that exists with exactly these bytes
    /// is an earlier attempt of this one whose response was lost.
    async fn put_batch(&self, sealed: &Sealed) -> Result<()> {
        if self
            .store
            .put_if_absent(&sealed.key, sealed.bytes.clone())
            .await?
        {
            return Ok(());
        }
        match self.store.get(&sealed.key).await? {
            Some((existing, _)) if existing == sealed.bytes => Ok(()),
            _ => Err(Error::Corrupt {
                key: sealed.key.clone(),
                reason: "audit batch key already exists".into(),
            }),
        }
    }

    /// Write order (design 0012, #191): W0 batch PUT -> W1 head file PUT ->
    /// W2 (once per replica) registration CAS in `streams.json`.
    async fn record_head(&self, chain: &mut ChainState, head: StreamHead) -> Result<()> {
        if let Err(e) = self.put_head_file(&head).await {
            chain.unrecorded_head = Some(head);
            return Err(e);
        }
        if !chain.registered {
            self.ensure_registered(chain, head.updated_ms).await?;
        }
        Ok(())
    }

    async fn put_head_file(&self, head: &StreamHead) -> Result<()> {
        let key = head_file_key(&self.replica);
        let mut hf = HeadFile {
            head: head.clone(),
            mac: None,
        };
        hf.mac = Some(self.key.seal(&key, &hf.canonical_body()));
        let encoded = Bytes::from(serde_json::to_vec(&hf).expect("HeadFile is serializable"));
        self.store.put(&key, encoded).await?;
        Ok(())
    }

    async fn ensure_registered(&self, chain: &mut ChainState, now: i64) -> Result<()> {
        self.register_stream(now).await?;
        chain.registered = true;
        Ok(())
    }

    async fn register_stream(&self, now: i64) -> Result<()> {
        for attempt in 0..CAS_ATTEMPTS {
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
            if manifest.streams.contains_key(&self.replica) {
                return Ok(());
            }
            manifest.v = AUDIT_SCHEMA;
            manifest.streams.insert(
                self.replica.clone(),
                StreamHead {
                    head_seq: 0,
                    head_key: head_file_key(&self.replica),
                    head_hash: String::new(),
                    updated_ms: now,
                },
            );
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
            if attempt + 1 < CAS_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis((attempt as u64 + 1).min(10))).await;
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
