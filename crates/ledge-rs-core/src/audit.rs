//! Audit events and the tamper-evident object-storage audit log
//! (design 0012, #31 and #153).
//!
//! Core reports every successful change of a branch or tag to an optional
//! [`RefObserver`], with who did it and, when the change came through a
//! service, the request it belonged to. The context travels explicitly on
//! the repository handle ([`Repository::with_context`](crate::Repository::with_context)),
//! never through task-locals, so spawned tasks and retries keep it.
//!
//! [`AuditWriter`], [`read_audit_events`] and [`verify_audit_log`] implement
//! the authoritative object-storage audit log under `<root>/_ledge/audit/`:
//! - batched create-only JSONL objects at
//!   `_ledge/audit/<yyyy-mm-dd>/<replica>/<seq>.jsonl`, each sealed with a
//!   keyed BLAKE3 MAC bound to its storage key and chained to the previous
//!   batch of that replica;
//! - a MAC-sealed replica-stream manifest at `_ledge/audit/streams.json`,
//!   updated by compare-and-swap so deleting an entire `<replica>/` prefix or
//!   truncating a replica's tail is detected by [`verify_audit_log`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::id::CommitId;
use crate::store::Store;

/// Schema version of audit events, batch seals and the stream manifest.
pub const AUDIT_SCHEMA: u32 = 1;

/// Minimum length of the integrity secret (`LEDGE_INTEGRITY_KEY`).
pub const MIN_AUDIT_SECRET_LEN: usize = 32;

/// Maximum events written in a single batch before an immediate flush.
pub const MAX_BATCH_EVENTS: usize = 1_000;

const AUDIT_PREFIX: &str = "_ledge/audit";
const MANIFEST_KEY: &str = "_ledge/audit/streams.json";
const KEY_CONTEXT: &str = "ledge audit integrity v1";
const CAS_ATTEMPTS: usize = 16;

/// The request a change belongs to, as the service authenticated it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditContext {
    /// The service's request id (`x-request-id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// How the principal authenticated: `oidc`, `service` or `anonymous`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal_kind: Option<String>,
    /// Whether the principal is a global admin.
    #[serde(default)]
    pub admin: bool,
}

/// One successful change of a branch or tag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefEvent {
    /// Repository name (empty outside a catalog).
    pub repo: String,
    /// `branch:<name>` or `tag:<name>`.
    #[serde(rename = "ref")]
    pub reference: String,
    /// `create`, `delete`, `commit`, `merge`, `revert`, `reset`, `reset-hard`.
    pub op: &'static str,
    /// Commit before (`None` for a new ref).
    pub before: Option<CommitId>,
    /// Commit after (`None` for a deleted ref).
    pub after: Option<CommitId>,
    /// Who made the change (the handle's committer).
    pub committer: String,
    /// The author claimed, if different.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// The request, when the change came through a service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<AuditContext>,
    /// Paths changed, sorted, if there were at most
    /// [`RepoOptions::audit_max_paths`](crate::RepoOptions::audit_max_paths).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// How many paths changed, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<usize>,
    /// The change set was known but too large to list.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub paths_truncated: bool,
}

/// Receives [`RefEvent`]s. Called after the ref moved, on the task that
/// moved it: implementations must not block (queue the event instead).
pub trait RefObserver: Send + Sync + fmt::Debug {
    /// A branch or tag changed.
    fn ref_moved(&self, event: &RefEvent);
}

/// Keyed BLAKE3 credentials for sealing and verifying audit batches and
/// `_ledge/audit/streams.json` (derived from `LEDGE_INTEGRITY_KEY`).
#[derive(Clone)]
pub struct AuditKey {
    current: [u8; 32],
    previous: Option<[u8; 32]>,
}

impl fmt::Debug for AuditKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuditKey")
            .field("previous", &self.previous.is_some())
            .finish_non_exhaustive()
    }
}

impl AuditKey {
    /// Derive audit MAC keys from `secret` (and optional `previous` during rotation).
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] if a secret is shorter than [`MIN_AUDIT_SECRET_LEN`].
    pub fn new(secret: &str, previous: Option<&str>) -> Result<Self> {
        let derive = |s: &str, name: &'static str| {
            if s.len() < MIN_AUDIT_SECRET_LEN {
                return Err(Error::Invalid {
                    what: name.into(),
                    value: format!("must be at least {MIN_AUDIT_SECRET_LEN} characters"),
                });
            }
            Ok(blake3::derive_key(KEY_CONTEXT, s.as_bytes()))
        };
        Ok(Self {
            current: derive(secret, "LEDGE_INTEGRITY_KEY")?,
            previous: previous
                .map(|p| derive(p, "LEDGE_INTEGRITY_KEY_PREVIOUS"))
                .transpose()?,
        })
    }

    fn mac_with(key: &[u8; 32], location: &str, body: &[u8]) -> blake3::Hash {
        let mut h = blake3::Hasher::new_keyed(key);
        h.update(location.as_bytes());
        h.update(b"\n");
        h.update(body);
        h.finalize()
    }

    /// Seal `body` bound to relative storage `location` using the current key.
    #[must_use]
    pub fn seal(&self, location: &str, body: &[u8]) -> String {
        Self::mac_with(&self.current, location, body)
            .to_hex()
            .to_string()
    }

    /// Constant-time check of `mac` against `current` (or `previous`).
    #[must_use]
    pub fn verify(&self, location: &str, body: &[u8], mac: Option<&str>) -> bool {
        let Some(Ok(expected)) = mac.map(blake3::Hash::from_hex) else {
            return false;
        };
        expected == Self::mac_with(&self.current, location, body)
            || self
                .previous
                .as_ref()
                .is_some_and(|k| expected == Self::mac_with(k, location, body))
    }
}

/// Trailing seal line of each `_ledge/audit/<day>/<replica>/<seq>.jsonl` batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BatchSeal {
    v: u32,
    kind: String,
    day: String,
    replica: String,
    seq: u64,
    events: usize,
    prev: Option<String>,
    events_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mac: Option<String>,
}

impl BatchSeal {
    fn canonical_body(&self) -> Vec<u8> {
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

/// MAC-sealed manifest of all replica audit streams (`_ledge/audit/streams.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamManifest {
    /// Schema version ([`AUDIT_SCHEMA`]).
    pub v: u32,
    /// Active and historical replica stream heads, keyed by replica id.
    pub streams: BTreeMap<String, StreamHead>,
    /// Keyed BLAKE3 MAC bound to `_ledge/audit/streams.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
}

impl StreamManifest {
    fn canonical_body(&self) -> Vec<u8> {
        let mut unsealed = self.clone();
        unsealed.mac = None;
        serde_json::to_vec(&unsealed).expect("StreamManifest is serializable")
    }
}

#[derive(Debug, Default)]
struct ChainState {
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

/// Filter for reading audit events from the storage sink.
#[derive(Clone, Debug, Default)]
pub struct AuditFilter {
    /// Only events with `time >= since_ms` (Unix ms).
    pub since_ms: Option<i64>,
    /// Only events concerning this repository (`repo` field, or `admin` `subject`).
    pub repo: Option<String>,
    /// Only events of this kind (`ref`, `request` or `admin`).
    pub kind: Option<String>,
    /// Maximum number of most-recent matching events returned (0 means 200).
    pub limit: usize,
}

/// Read matching audit events from `<root>/_ledge/audit/`, ordered chronologically.
///
/// # Errors
/// Returns an error if listing or reading storage objects fails, or if a batch
/// contains malformed JSON.
pub async fn read_audit_events(store: &Store, filter: &AuditFilter) -> Result<Vec<Value>> {
    let min_day = filter.since_ms.map(format_utc_day);
    let mut keys = store.list(AUDIT_PREFIX).await?;
    keys.sort();
    let mut matched: Vec<(i64, usize, Value)> = Vec::new();
    let mut ordinal = 0usize;

    for key in keys {
        if key == MANIFEST_KEY {
            continue;
        }
        let Some((day, _, _)) = parse_batch_key(&key) else {
            continue;
        };
        if min_day.as_deref().is_some_and(|d| day < d) {
            continue;
        }
        let Some((bytes, _)) = store.get(&key).await? else {
            continue;
        };
        let text = std::str::from_utf8(&bytes).map_err(|e| Error::Corrupt {
            key: key.clone(),
            reason: format!("non-UTF-8 audit batch: {e}"),
        })?;
        for line in text.lines().filter(|l| !l.is_empty()) {
            let v: Value = serde_json::from_str(line).map_err(|e| Error::Corrupt {
                key: key.clone(),
                reason: format!("invalid JSON line: {e}"),
            })?;
            let kind = v.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "seal" {
                continue;
            }
            let time = v.get("time").and_then(Value::as_i64).unwrap_or(0);
            if filter.since_ms.is_some_and(|s| time < s) {
                continue;
            }
            if filter.kind.as_deref().is_some_and(|k| kind != k) {
                continue;
            }
            if let Some(r) = filter.repo.as_deref() {
                let in_repo = v.get("repo").and_then(Value::as_str) == Some(r)
                    || (kind == "admin" && v.get("subject").and_then(Value::as_str) == Some(r));
                if !in_repo {
                    continue;
                }
            }
            matched.push((time, ordinal, v));
            ordinal += 1;
        }
    }
    matched.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let limit = if filter.limit == 0 { 200 } else { filter.limit };
    if matched.len() > limit {
        matched.drain(..matched.len() - limit);
    }
    Ok(matched.into_iter().map(|(_, _, v)| v).collect())
}

/// One integrity problem found in `_ledge/audit/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditProblem {
    /// Machine-readable problem slug (e.g. `batch-mac-invalid`, `sequence-gap`,
    /// `chain-broken`, `stream-deleted`, `stream-truncated`, `manifest-missing`).
    pub kind: String,
    /// Relative storage key affected.
    pub key: String,
    /// Human-readable explanation.
    pub detail: String,
}

impl AuditProblem {
    fn new(kind: &'static str, key: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            key: key.into(),
            detail: detail.into(),
        }
    }
}

/// Result of [`verify_audit_log`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditVerifyReport {
    /// Replica streams verified.
    pub streams: u64,
    /// Batch objects verified.
    pub batches: u64,
    /// Audit event lines verified across all batches.
    pub events: u64,
    /// Integrity problems detected (empty when clean).
    pub problems: Vec<AuditProblem>,
}

impl AuditVerifyReport {
    /// `true` when no integrity or completeness problems were found.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.problems.is_empty()
    }
}

struct ParsedBatch {
    key: String,
    seq: u64,
    events: u64,
    prev: Option<String>,
    object_hash: String,
}

/// Verify every audit batch and `_ledge/audit/streams.json` under `store`.
///
/// Detects modified event lines, forged or unsealed batches, moved batches,
/// sequence gaps within a replica stream, broken `prev` hash links, truncated
/// stream tails, and deleted `<replica>/` prefixes.
///
/// # Errors
/// Returns an error only if storage I/O itself fails; corruption and tampering
/// are recorded in [`AuditVerifyReport::problems`].
pub async fn verify_audit_log(store: &Store, key: &AuditKey) -> Result<AuditVerifyReport> {
    let mut report = AuditVerifyReport::default();
    let mut keys = store.list(AUDIT_PREFIX).await?;
    keys.sort();

    let manifest = load_and_verify_manifest(store, key, &keys, &mut report.problems).await?;
    let mut by_replica: BTreeMap<String, Vec<(u64, String)>> = BTreeMap::new();

    for k in &keys {
        if k == MANIFEST_KEY {
            continue;
        }
        let Some((_, replica, seq)) = parse_batch_key(k) else {
            report.problems.push(AuditProblem::new(
                "unexpected-object",
                k.clone(),
                "unexpected object path under _ledge/audit/",
            ));
            continue;
        };
        by_replica
            .entry(replica.to_owned())
            .or_default()
            .push((seq, k.clone()));
    }

    for (replica, mut items) in by_replica {
        report.streams += 1;
        items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        verify_replica_stream(store, key, &replica, &items, manifest.as_ref(), &mut report).await?;
    }

    if let Some(m) = &manifest {
        for (replica, head) in &m.streams {
            let present = keys
                .iter()
                .any(|k| parse_batch_key(k).is_some_and(|(_, r, _)| r == replica.as_str()));
            if !present {
                report.problems.push(AuditProblem::new(
                    "stream-deleted",
                    head.head_key.clone(),
                    format!(
                        "replica stream {replica} (expected up to seq {}) is missing from storage",
                        head.head_seq
                    ),
                ));
            }
        }
    }
    Ok(report)
}

async fn load_and_verify_manifest(
    store: &Store,
    key: &AuditKey,
    keys: &[String],
    problems: &mut Vec<AuditProblem>,
) -> Result<Option<StreamManifest>> {
    let has_batches = keys.iter().any(|k| k != MANIFEST_KEY);
    let Some((bytes, _)) = store.get(MANIFEST_KEY).await? else {
        if has_batches {
            problems.push(AuditProblem::new(
                "manifest-missing",
                MANIFEST_KEY,
                "audit batches exist but _ledge/audit/streams.json is missing",
            ));
        }
        return Ok(None);
    };
    let Ok(m) = serde_json::from_slice::<StreamManifest>(&bytes) else {
        problems.push(AuditProblem::new(
            "manifest-corrupt",
            MANIFEST_KEY,
            "invalid JSON in _ledge/audit/streams.json",
        ));
        return Ok(None);
    };
    if m.v != AUDIT_SCHEMA {
        problems.push(AuditProblem::new(
            "manifest-corrupt",
            MANIFEST_KEY,
            format!("unsupported manifest schema version {}", m.v),
        ));
        return Ok(None);
    }
    if !key.verify(MANIFEST_KEY, &m.canonical_body(), m.mac.as_deref()) {
        problems.push(AuditProblem::new(
            "manifest-mac-invalid",
            MANIFEST_KEY,
            "manifest MAC is missing or invalid",
        ));
        return Ok(None);
    }
    Ok(Some(m))
}

async fn verify_replica_stream(
    store: &Store,
    key: &AuditKey,
    replica: &str,
    items: &[(u64, String)],
    manifest: Option<&StreamManifest>,
    report: &mut AuditVerifyReport,
) -> Result<()> {
    let mut expected_seq = 1u64;
    let mut prev_hash: Option<String> = None;
    let mut last_good: Option<(u64, String)> = None;

    for (seq, batch_key) in items {
        let Some((bytes, _)) = store.get(batch_key).await? else {
            report.problems.push(AuditProblem::new(
                "sequence-gap",
                batch_key.clone(),
                "batch disappeared during verification",
            ));
            continue;
        };
        report.batches += 1;
        if *seq != expected_seq {
            report.problems.push(AuditProblem::new(
                "sequence-gap",
                batch_key.clone(),
                format!("replica {replica}: expected seq {expected_seq}, found seq {seq}"),
            ));
        }
        expected_seq = seq.saturating_add(1);

        if let Some(parsed) =
            check_batch_bytes(batch_key, replica, *seq, &bytes, key, &mut report.problems)
        {
            report.events += parsed.events;
            if parsed.prev != prev_hash {
                report.problems.push(AuditProblem::new(
                    "chain-broken",
                    parsed.key.clone(),
                    format!(
                        "replica {replica} seq {}: prev {:?} does not match previous batch {:?}",
                        parsed.seq, parsed.prev, prev_hash
                    ),
                ));
            }
            prev_hash = Some(parsed.object_hash.clone());
            last_good = Some((parsed.seq, parsed.object_hash));
        } else {
            prev_hash = Some(blake3::hash(&bytes).to_hex().to_string());
        }
    }

    if let Some(head) = manifest.and_then(|m| m.streams.get(replica)) {
        match last_good {
            Some((max_seq, _)) if max_seq < head.head_seq => {
                report.problems.push(AuditProblem::new(
                    "stream-truncated",
                    head.head_key.clone(),
                    format!(
                        "replica {replica} ends at seq {max_seq}, manifest expects seq {}",
                        head.head_seq
                    ),
                ));
            }
            Some((max_seq, ref hash)) if max_seq == head.head_seq && hash != &head.head_hash => {
                report.problems.push(AuditProblem::new(
                    "stream-truncated",
                    head.head_key.clone(),
                    format!("replica {replica} head hash at seq {max_seq} does not match manifest"),
                ));
            }
            None => {
                report.problems.push(AuditProblem::new(
                    "stream-truncated",
                    head.head_key.clone(),
                    format!(
                        "replica {replica} has no valid head batch (manifest expects seq {})",
                        head.head_seq
                    ),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_batch_bytes(
    batch_key: &str,
    expected_replica: &str,
    expected_seq: u64,
    bytes: &[u8],
    key: &AuditKey,
    problems: &mut Vec<AuditProblem>,
) -> Option<ParsedBatch> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        problems.push(AuditProblem::new(
            "batch-corrupt",
            batch_key,
            "batch is not valid UTF-8",
        ));
        return None;
    };
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    let Some((events_part, seal_line)) = split_events_and_seal(trimmed) else {
        problems.push(AuditProblem::new(
            "batch-corrupt",
            batch_key,
            "batch must contain at least one event line and a trailing seal line",
        ));
        return None;
    };
    let Ok(seal) = serde_json::from_str::<BatchSeal>(seal_line) else {
        problems.push(AuditProblem::new(
            "batch-corrupt",
            batch_key,
            "trailing line is not a valid batch seal",
        ));
        return None;
    };
    if seal.kind != "seal" || seal.v != AUDIT_SCHEMA {
        problems.push(AuditProblem::new(
            "batch-corrupt",
            batch_key,
            "invalid seal kind or schema version",
        ));
        return None;
    }
    if seal.replica != expected_replica || seal.seq != expected_seq {
        problems.push(AuditProblem::new(
            "batch-mac-invalid",
            batch_key,
            format!(
                "seal header ({}/{}) does not match key ({expected_replica}/{expected_seq})",
                seal.replica, seal.seq
            ),
        ));
        return None;
    }
    if !key.verify(batch_key, &seal.canonical_body(), seal.mac.as_deref()) {
        problems.push(AuditProblem::new(
            "batch-mac-invalid",
            batch_key,
            "batch MAC is missing or invalid",
        ));
        return None;
    }
    let mut count = 0usize;
    for line in events_part.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            problems.push(AuditProblem::new(
                "batch-corrupt",
                batch_key,
                "malformed JSON event line",
            ));
            return None;
        };
        if !v.is_object() {
            problems.push(AuditProblem::new(
                "batch-corrupt",
                batch_key,
                "audit event line is not a JSON object",
            ));
            return None;
        }
        count += 1;
    }
    let mut events_with_nl = Vec::with_capacity(events_part.len() + 1);
    events_with_nl.extend_from_slice(events_part.as_bytes());
    events_with_nl.push(b'\n');
    let actual_blake3 = blake3::hash(&events_with_nl).to_hex().to_string();
    if count != seal.events || actual_blake3 != seal.events_blake3 {
        problems.push(AuditProblem::new(
            "batch-corrupt",
            batch_key,
            "event lines do not match sealed count or BLAKE3 digest",
        ));
        return None;
    }
    Some(ParsedBatch {
        key: batch_key.into(),
        seq: seal.seq,
        events: count as u64,
        prev: seal.prev,
        object_hash: blake3::hash(bytes).to_hex().to_string(),
    })
}

fn split_events_and_seal(trimmed: &str) -> Option<(&str, &str)> {
    let idx = trimmed.rfind('\n')?;
    Some((&trimmed[..idx], &trimmed[idx + 1..]))
}

fn parse_batch_key(key: &str) -> Option<(&str, &str, u64)> {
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

fn default_replica_id() -> String {
    let id = ulid::Ulid::generate().to_string().to_ascii_lowercase();
    match std::env::var("HOSTNAME") {
        Ok(h) if !h.trim().is_empty() => format!("{}-{id}", sanitize_segment(h.trim())),
        _ => id,
    }
}

fn sanitize_segment(s: &str) -> String {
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

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Format Unix milliseconds as a proleptic Gregorian UTC `YYYY-MM-DD` string
/// (Howard Hinnant's civil-from-days algorithm).
#[must_use]
pub fn format_utc_day(time_ms: i64) -> String {
    let z = time_ms.div_euclid(86_400_000) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

/// Parse a `since` specification (`24h`, `30m`, `7d`, `90s`, `YYYY-MM-DD`, or
/// Unix milliseconds) relative to `now_ms`.
///
/// # Errors
/// Returns [`Error::Invalid`] if `spec` does not match any supported format.
pub fn parse_since_ms(spec: &str, now_ms: i64) -> Result<i64> {
    let s = spec.trim();
    if let Ok(ms) = s.parse::<i64>() {
        return Ok(ms);
    }
    if let Some((y, m, d)) = parse_yyyy_mm_dd(s) {
        return Ok(days_from_civil(y, m, d) * 86_400_000);
    }
    for (suffix, unit_ms) in [
        ("ms", 1_i64),
        ("s", 1_000),
        ("m", 60_000),
        ("h", 3_600_000),
        ("d", 86_400_000),
    ] {
        if let Some(num) = s.strip_suffix(suffix)
            && let Ok(n) = num.parse::<i64>()
            && n >= 0
        {
            return Ok(now_ms.saturating_sub(n.saturating_mul(unit_ms)));
        }
    }
    Err(Error::Invalid {
        what: "since (e.g. 24h, 30m, 7d, YYYY-MM-DD, or unix ms)".into(),
        value: spec.to_owned(),
    })
}

fn parse_yyyy_mm_dd(s: &str) -> Option<(i64, u32, u32)> {
    let mut parts = s.split('-');
    let y: i64 = parts.next().filter(|p| p.len() == 4)?.parse().ok()?;
    let m: u32 = parts.next().filter(|p| p.len() == 2)?.parse().ok()?;
    let d: u32 = parts.next().filter(|p| p.len() == 2)?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400).cast_unsigned();
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe.cast_signed() - 719_468
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn utc_day_and_since_roundtrip() {
        assert_eq!(format_utc_day(0), "1970-01-01");
        assert_eq!(format_utc_day(951_782_400_000), "2000-02-29");
        let ms = parse_since_ms("2026-12-20", 0).unwrap();
        assert_eq!(format_utc_day(ms), "2026-12-20");
        assert_eq!(parse_since_ms("24h", 100_000_000).unwrap(), 13_600_000);
        assert_eq!(parse_since_ms("1500", 99_999).unwrap(), 1_500);
        assert!(parse_since_ms("nonsense", 0).is_err());
    }

    #[tokio::test]
    async fn batches_verify_and_detect_tampering_gaps_and_deleted_streams() {
        let raw: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let store = Store::new(raw, "lake");
        let key = AuditKey::new(&"k".repeat(32), None).unwrap();
        let w1 = AuditWriter::new(store.clone(), key.clone(), Some("pod-a".into()));
        let w2 = AuditWriter::new(store.clone(), key.clone(), Some("pod-b".into()));

        w1.push_line(r#"{"v":1,"kind":"ref","time":1000,"repo":"sales","op":"commit"}"#.into());
        w1.push_line(r#"{"v":1,"kind":"request","time":1001,"repo":"sales","status":200}"#.into());
        let k1 = w1.flush().await.unwrap();
        assert_eq!(k1.len(), 1);

        w1.push_line(r#"{"v":1,"kind":"admin","time":2000,"subject":"sales"}"#.into());
        let k2 = w1.flush().await.unwrap();
        assert_eq!(k2.len(), 1);

        w2.push_line(r#"{"v":1,"kind":"request","time":1500,"repo":"other","status":200}"#.into());
        let kb = w2.flush().await.unwrap();
        assert_eq!(kb.len(), 1);

        // Clean verification across 2 replicas, 3 batches, 4 events.
        let rep = verify_audit_log(&store, &key).await.unwrap();
        assert!(rep.is_clean(), "{:?}", rep.problems);
        assert_eq!((rep.streams, rep.batches, rep.events), (2, 3, 4));

        // Key rotation: verifying with rotated key + previous succeeds.
        let rotated = AuditKey::new(&"n".repeat(32), Some(&"k".repeat(32))).unwrap();
        assert!(verify_audit_log(&store, &rotated).await.unwrap().is_clean());

        // Filtering by repo and chronological ordering across replicas.
        let sales = read_audit_events(
            &store,
            &AuditFilter {
                repo: Some("sales".into()),
                ..AuditFilter::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(sales.len(), 3);
        let all = read_audit_events(&store, &AuditFilter::default())
            .await
            .unwrap();
        let times: Vec<i64> = all.iter().map(|e| e["time"].as_i64().unwrap()).collect();
        assert_eq!(times, vec![1000, 1001, 1500, 2000]);

        // 1. Wrong key detects forged/untrusted MACs.
        let wrong = AuditKey::new(&"w".repeat(32), None).unwrap();
        let bad_key = verify_audit_log(&store, &wrong).await.unwrap();
        assert!(!bad_key.is_clean());

        // 2. Modifying an event byte in batch 1 breaks verification.
        let (orig_b1, _) = store.get(&k1[0]).await.unwrap().unwrap();
        let tampered = String::from_utf8(orig_b1.to_vec())
            .unwrap()
            .replacen("sales", "fraud", 1);
        store.put(&k1[0], Bytes::from(tampered)).await.unwrap();
        let rep = verify_audit_log(&store, &key).await.unwrap();
        assert!(rep.problems.iter().any(|p| p.kind == "batch-corrupt"));
        store.put(&k1[0], orig_b1.clone()).await.unwrap();
        assert!(verify_audit_log(&store, &key).await.unwrap().is_clean());

        // 3. Deleting batch 1 creates a sequence gap + broken prev hash chain on batch 2.
        store.delete(&k1[0]).await.unwrap();
        let rep = verify_audit_log(&store, &key).await.unwrap();
        assert!(rep.problems.iter().any(|p| p.kind == "sequence-gap"));
        assert!(rep.problems.iter().any(|p| p.kind == "chain-broken"));
        store.put(&k1[0], orig_b1).await.unwrap();

        // 4. Deleting batch 2 (tail truncation) is caught via streams.json head_seq.
        let (orig_b2, _) = store.get(&k2[0]).await.unwrap().unwrap();
        store.delete(&k2[0]).await.unwrap();
        let rep = verify_audit_log(&store, &key).await.unwrap();
        assert!(rep.problems.iter().any(|p| p.kind == "stream-truncated"));
        store.put(&k2[0], orig_b2).await.unwrap();

        // 5. Deleting an entire replica's prefix (`pod-b`) is caught via streams.json!
        store.delete(&kb[0]).await.unwrap();
        let rep = verify_audit_log(&store, &key).await.unwrap();
        assert!(rep.problems.iter().any(|p| p.kind == "stream-deleted"));
    }
}
