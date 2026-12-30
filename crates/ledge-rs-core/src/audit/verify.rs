//! Verifying the audit log: every batch's seal, every chain, every replica's stream.

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Result;
use crate::store::Store;

use super::format::{
    BatchSeal, HeadFile, StreamHead, StreamManifest, head_file_key, is_registration,
    parse_batch_key, parse_head_key, split_events_and_seal,
};
use super::key::AuditKey;
use super::{AUDIT_PREFIX, AUDIT_SCHEMA, HEADS_PREFIX, MANIFEST_KEY};

/// One integrity problem (or notice) found in `_ledge/audit/` or `_ledge/audit-heads/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditProblem {
    /// Machine-readable problem slug (e.g. `batch-mac-invalid`, `sequence-gap`,
    /// `chain-broken`, `stream-deleted`, `stream-truncated`, `manifest-missing`,
    /// `stream-head-missing`, `stream-head-mac-invalid`, `stream-unregistered`).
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
    /// Non-fatal notices (e.g. `stream-unregistered`). Does not affect [`Self::is_clean`].
    #[serde(default)]
    pub notices: Vec<AuditProblem>,
}

impl AuditVerifyReport {
    /// `true` when no integrity or completeness problems were found.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.problems.is_empty()
    }
}

pub(super) struct ParsedBatch {
    key: String,
    seq: u64,
    events: u64,
    prev: Option<String>,
    object_hash: String,
}

struct Snapshot {
    manifest: Option<Bytes>,
    heads: BTreeMap<String, Bytes>,
    batch_keys: Vec<String>,
}

/// Strict read order (design 0012, #191): V1 GET `streams.json`, V2 LIST and
/// GET `_ledge/audit-heads/`, V3 LIST `_ledge/audit/`.
///
/// The reverse of the writer's order (W0 batch -> W1 head -> W2 registration),
/// so a live replica cannot trigger a false alarm.
async fn read_snapshot(store: &Store) -> Result<Snapshot> {
    let manifest = store.get(MANIFEST_KEY).await?.map(|(bytes, _)| bytes);
    let mut head_keys = store.list(HEADS_PREFIX).await?;
    head_keys.sort();
    let mut heads = BTreeMap::new();
    for hk in head_keys {
        if let Some((bytes, _)) = store.get(&hk).await? {
            heads.insert(hk, bytes);
        }
    }
    let mut batch_keys = store.list(AUDIT_PREFIX).await?;
    batch_keys.sort();
    Ok(Snapshot {
        manifest,
        heads,
        batch_keys,
    })
}

/// Verify every audit batch, per-replica head file under `_ledge/audit-heads/`,
/// and `_ledge/audit/streams.json` under `store`.
///
/// Detects modified event lines, forged or unsealed batches, moved batches,
/// sequence gaps within a replica stream, broken `prev` hash links, truncated
/// stream tails, missing or forged head files, and deleted `<replica>/`
/// prefixes. Streams not yet registered in `streams.json` are reported in
/// [`AuditVerifyReport::notices`] rather than `problems`.
///
/// # Errors
/// Returns an error only if storage I/O itself fails; corruption and tampering
/// are recorded in [`AuditVerifyReport::problems`].
pub async fn verify_audit_log(store: &Store, key: &AuditKey) -> Result<AuditVerifyReport> {
    let mut report = AuditVerifyReport::default();
    let mut snap = read_snapshot(store).await?;
    let has_batches = snap.batch_keys.iter().any(|k| k != MANIFEST_KEY);
    if snap.manifest.is_none() && (!snap.heads.is_empty() || has_batches) {
        // Maybe the lake's first flush landed in between: re-run V1 -> V2 -> V3 once.
        snap = read_snapshot(store).await?;
    }

    let manifest = check_manifest(
        snap.manifest.as_deref(),
        key,
        !snap.heads.is_empty() || snap.batch_keys.iter().any(|k| k != MANIFEST_KEY),
        &mut report.problems,
    );

    let mut valid_heads: BTreeMap<String, StreamHead> = BTreeMap::new();
    let mut observed_heads: BTreeSet<String> = BTreeSet::new();
    collect_heads(
        &snap.heads,
        key,
        &mut valid_heads,
        &mut observed_heads,
        &mut report.problems,
    );
    let mut by_replica = group_batches(&snap.batch_keys, &mut report.problems);

    for (replica, items) in &mut by_replica {
        report.streams += 1;
        items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let (last_good, seq_hashes) =
            verify_replica_stream(store, key, replica, items, &mut report).await?;
        verify_stream_heads(
            replica,
            manifest.as_ref().and_then(|m| m.streams.get(replica)),
            valid_heads.get(replica),
            last_good.as_ref(),
            &seq_hashes,
            &mut report.problems,
        );
    }

    check_manifest_entries(
        manifest.as_ref(),
        &snap.heads,
        &by_replica,
        &valid_heads,
        &mut report.problems,
    );
    if let Some(m) = &manifest {
        report_unregistered(
            store,
            key,
            m,
            &snap.heads,
            &by_replica,
            observed_heads,
            &mut report.notices,
        )
        .await?;
    }

    Ok(report)
}

fn collect_heads(
    heads: &BTreeMap<String, Bytes>,
    key: &AuditKey,
    valid_heads: &mut BTreeMap<String, StreamHead>,
    observed_heads: &mut BTreeSet<String>,
    problems: &mut Vec<AuditProblem>,
) {
    for (hk, bytes) in heads {
        let Some(replica) = parse_head_key(hk) else {
            problems.push(AuditProblem::new(
                "unexpected-object",
                hk.clone(),
                "unexpected object path under _ledge/audit-heads/",
            ));
            continue;
        };
        match check_head_file(hk, bytes, key) {
            Ok(head) => {
                observed_heads.insert(replica.to_owned());
                valid_heads.insert(replica.to_owned(), head);
            }
            Err(problem) => problems.push(problem),
        }
    }
}

fn group_batches(
    batch_keys: &[String],
    problems: &mut Vec<AuditProblem>,
) -> BTreeMap<String, Vec<(u64, String)>> {
    let mut by_replica: BTreeMap<String, Vec<(u64, String)>> = BTreeMap::new();
    for k in batch_keys {
        if k == MANIFEST_KEY {
            continue;
        }
        let Some((_, replica, seq)) = parse_batch_key(k) else {
            problems.push(AuditProblem::new(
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
    by_replica
}

fn verify_stream_heads(
    replica: &str,
    manifest_entry: Option<&StreamHead>,
    head_file_entry: Option<&StreamHead>,
    last_good: Option<&(u64, String)>,
    seq_hashes: &BTreeMap<u64, String>,
    problems: &mut Vec<AuditProblem>,
) {
    if let Some(entry) = manifest_entry {
        if is_registration(entry) {
            if let Some(head) = head_file_entry {
                check_head_against_batches(replica, head, last_good, seq_hashes, problems);
            }
        } else {
            // Legacy v0.1 entry with head_seq > 0.
            check_head_against_batches(replica, entry, last_good, seq_hashes, problems);
            if let Some(head) = head_file_entry {
                check_head_against_batches(replica, head, last_good, seq_hashes, problems);
            }
        }
    } else if let Some(head) = head_file_entry {
        // Unregistered stream: still check truncation against its head file.
        check_head_against_batches(replica, head, last_good, seq_hashes, problems);
    }
}

fn check_manifest_entries(
    manifest: Option<&StreamManifest>,
    heads: &BTreeMap<String, Bytes>,
    by_replica: &BTreeMap<String, Vec<(u64, String)>>,
    valid_heads: &BTreeMap<String, StreamHead>,
    problems: &mut Vec<AuditProblem>,
) {
    if let Some(m) = manifest {
        for (replica, entry) in &m.streams {
            let present = by_replica.contains_key(replica);
            if is_registration(entry) {
                if !present {
                    problems.push(AuditProblem::new(
                        "stream-deleted",
                        entry.head_key.clone(),
                        format!(
                            "replica stream {replica} (registered at {}) is missing from storage",
                            entry.head_key
                        ),
                    ));
                } else if !heads.contains_key(&entry.head_key) {
                    problems.push(AuditProblem::new(
                        "stream-head-missing",
                        entry.head_key.clone(),
                        format!(
                            "replica stream {replica} is registered, but {} is missing",
                            entry.head_key
                        ),
                    ));
                }
            } else if !present {
                problems.push(AuditProblem::new(
                    "stream-deleted",
                    entry.head_key.clone(),
                    format!(
                        "replica stream {replica} (expected up to seq {}) is missing from storage",
                        entry.head_seq
                    ),
                ));
            }
        }
    }

    // An unregistered head file with no batches at all cannot come from a live
    // replica because W0 < W1 < V2 < V3.
    for (replica, head) in valid_heads {
        let in_manifest = manifest.is_some_and(|m| m.streams.contains_key(replica));
        if !in_manifest && !by_replica.contains_key(replica) {
            problems.push(AuditProblem::new(
                "stream-truncated",
                head_file_key(replica),
                format!(
                    "replica {replica} has head seq {} but no batches in storage",
                    head.head_seq
                ),
            ));
        }
    }
}

/// Unregistered streams are a notice, never a failure (design 0012, #191).
/// Re-read `streams.json` once before reporting to clear most W1/W2 races;
/// never use the re-read manifest for `stream-deleted` or `stream-head-missing`.
async fn report_unregistered(
    store: &Store,
    key: &AuditKey,
    manifest: &StreamManifest,
    heads: &BTreeMap<String, Bytes>,
    by_replica: &BTreeMap<String, Vec<(u64, String)>>,
    observed_heads: BTreeSet<String>,
    notices: &mut Vec<AuditProblem>,
) -> Result<()> {
    let mut observed: BTreeSet<String> = by_replica.keys().cloned().collect();
    observed.extend(observed_heads);
    let unregistered: Vec<String> = observed
        .into_iter()
        .filter(|r| !manifest.streams.contains_key(r))
        .collect();
    if unregistered.is_empty() {
        return Ok(());
    }
    let reread = store
        .get(MANIFEST_KEY)
        .await?
        .and_then(|(bytes, _)| parse_verified_manifest(&bytes, key));
    for replica in unregistered {
        if reread
            .as_ref()
            .is_some_and(|rm| rm.streams.contains_key(&replica))
        {
            continue;
        }
        let hk = head_file_key(&replica);
        let notice_key = if heads.contains_key(&hk) {
            hk
        } else {
            by_replica[&replica][0].1.clone()
        };
        notices.push(AuditProblem::new(
            "stream-unregistered",
            notice_key,
            format!("replica stream {replica} is not registered in {MANIFEST_KEY}"),
        ));
    }
    Ok(())
}

fn parse_verified_manifest(bytes: &[u8], key: &AuditKey) -> Option<StreamManifest> {
    let m: StreamManifest = serde_json::from_slice(bytes).ok()?;
    if m.v != AUDIT_SCHEMA {
        return None;
    }
    if !key.verify(MANIFEST_KEY, &m.canonical_body(), m.mac.as_deref()) {
        return None;
    }
    Some(m)
}

/// The manifest, if `bytes` hold one that can be trusted; what is wrong with
/// it goes to `problems`.
fn check_manifest(
    bytes: Option<&[u8]>,
    key: &AuditKey,
    has_streams: bool,
    problems: &mut Vec<AuditProblem>,
) -> Option<StreamManifest> {
    let Some(bytes) = bytes else {
        if has_streams {
            problems.push(AuditProblem::new(
                "manifest-missing",
                MANIFEST_KEY,
                "audit batches exist but _ledge/audit/streams.json is missing",
            ));
        }
        return None;
    };
    let Ok(m) = serde_json::from_slice::<StreamManifest>(bytes) else {
        problems.push(AuditProblem::new(
            "manifest-corrupt",
            MANIFEST_KEY,
            "invalid JSON in _ledge/audit/streams.json",
        ));
        return None;
    };
    if m.v != AUDIT_SCHEMA {
        problems.push(AuditProblem::new(
            "manifest-corrupt",
            MANIFEST_KEY,
            format!("unsupported manifest schema version {}", m.v),
        ));
        return None;
    }
    if !key.verify(MANIFEST_KEY, &m.canonical_body(), m.mac.as_deref()) {
        problems.push(AuditProblem::new(
            "manifest-mac-invalid",
            MANIFEST_KEY,
            "manifest MAC is missing or invalid",
        ));
        return None;
    }
    Some(m)
}

fn check_head_file(
    head_key: &str,
    bytes: &[u8],
    key: &AuditKey,
) -> Result<StreamHead, AuditProblem> {
    let Ok(hf) = serde_json::from_slice::<HeadFile>(bytes) else {
        return Err(AuditProblem::new(
            "stream-head-mac-invalid",
            head_key,
            "head file is not valid JSON",
        ));
    };
    if !key.verify(head_key, &hf.canonical_body(), hf.mac.as_deref()) {
        return Err(AuditProblem::new(
            "stream-head-mac-invalid",
            head_key,
            "head file MAC is missing or invalid",
        ));
    }
    Ok(hf.head)
}

fn check_head_against_batches(
    replica: &str,
    head: &StreamHead,
    last_good: Option<&(u64, String)>,
    seq_hashes: &BTreeMap<u64, String>,
    problems: &mut Vec<AuditProblem>,
) {
    match last_good {
        Some((max_seq, _)) if *max_seq < head.head_seq => {
            problems.push(AuditProblem::new(
                "stream-truncated",
                head.head_key.clone(),
                format!(
                    "replica {replica} ends at seq {max_seq}, head expects seq {}",
                    head.head_seq
                ),
            ));
        }
        Some(_) => {
            if let Some(hash) = seq_hashes.get(&head.head_seq)
                && hash != &head.head_hash
            {
                problems.push(AuditProblem::new(
                    "stream-truncated",
                    head.head_key.clone(),
                    format!(
                        "replica {replica} head hash at seq {} does not match recorded head",
                        head.head_seq
                    ),
                ));
            }
        }
        None => {
            problems.push(AuditProblem::new(
                "stream-truncated",
                head.head_key.clone(),
                format!(
                    "replica {replica} has no valid head batch (head expects seq {})",
                    head.head_seq
                ),
            ));
        }
    }
}

pub(super) async fn verify_replica_stream(
    store: &Store,
    key: &AuditKey,
    replica: &str,
    items: &[(u64, String)],
    report: &mut AuditVerifyReport,
) -> Result<(Option<(u64, String)>, BTreeMap<u64, String>)> {
    let mut expected_seq = 1u64;
    let mut prev_hash: Option<String> = None;
    let mut last_good: Option<(u64, String)> = None;
    let mut seq_hashes: BTreeMap<u64, String> = BTreeMap::new();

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
            seq_hashes.insert(parsed.seq, parsed.object_hash.clone());
            prev_hash = Some(parsed.object_hash.clone());
            last_good = Some((parsed.seq, parsed.object_hash));
        } else {
            prev_hash = Some(blake3::hash(&bytes).to_hex().to_string());
        }
    }

    Ok((last_good, seq_hashes))
}

pub(super) fn check_batch_bytes(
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;

    use super::super::read::{AuditFilter, read_audit_events};
    use super::super::writer::AuditWriter;
    use super::*;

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

    /// Every other problem kind (#348): the manifest missing, garbled, of
    /// another schema or forged; objects that aren't batches; a batch moved
    /// to another sequence number; and batches that don't parse.
    #[tokio::test]
    async fn manifest_and_batch_problems_are_each_reported() {
        let raw: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let store = Store::new(raw, "lake");
        let key = AuditKey::new(&"k".repeat(32), None).unwrap();
        let w = AuditWriter::new(store.clone(), key.clone(), Some("pod-a".into()));
        w.push_line(r#"{"v":1,"kind":"ref","time":1}"#.into());
        let k1 = w.flush().await.unwrap().remove(0);
        w.push_line(r#"{"v":1,"kind":"ref","time":2}"#.into());
        let k2 = w.flush().await.unwrap().remove(0);
        assert!(verify_audit_log(&store, &key).await.unwrap().is_clean());
        let kinds = |rep: &AuditVerifyReport| -> Vec<String> {
            rep.problems.iter().map(|p| p.kind.clone()).collect()
        };
        let check = |want: &'static str| {
            let (store, key) = (store.clone(), key.clone());
            async move {
                let rep = verify_audit_log(&store, &key).await.unwrap();
                assert!(
                    kinds(&rep).iter().any(|k| k == want),
                    "want {want}: {:?}",
                    rep.problems
                );
            }
        };

        let (manifest, _) = store.get(MANIFEST_KEY).await.unwrap().unwrap();
        store.delete(MANIFEST_KEY).await.unwrap();
        check("manifest-missing").await;
        store
            .put(MANIFEST_KEY, Bytes::from_static(b"{not json"))
            .await
            .unwrap();
        check("manifest-corrupt").await;
        let text = String::from_utf8(manifest.to_vec()).unwrap();
        let other_schema = text.replacen("\"v\":1", "\"v\":99", 1);
        assert_ne!(other_schema, text, "{text}");
        store
            .put(MANIFEST_KEY, Bytes::from(other_schema))
            .await
            .unwrap();
        check("manifest-corrupt").await;
        // A forged registration entry fails the manifest's MAC.
        let forged = text.replacen("\"head_seq\":0", "\"head_seq\":1", 1);
        assert_ne!(forged, text, "{text}");
        store.put(MANIFEST_KEY, Bytes::from(forged)).await.unwrap();
        check("manifest-mac-invalid").await;
        store.put(MANIFEST_KEY, manifest).await.unwrap();

        // Head file problems (#191): missing, invalid JSON, forged MAC, and
        // forged unregistered head file.
        let hk = head_file_key("pod-a");
        let (head_bytes, _) = store.get(&hk).await.unwrap().unwrap();
        store.delete(&hk).await.unwrap();
        check("stream-head-missing").await;
        store
            .put(&hk, Bytes::from_static(b"{not json"))
            .await
            .unwrap();
        check("stream-head-mac-invalid").await;
        let head_text = String::from_utf8(head_bytes.to_vec()).unwrap();
        let forged_head = head_text.replacen("\"head_seq\":2", "\"head_seq\":1", 1);
        assert_ne!(forged_head, head_text, "{head_text}");
        store.put(&hk, Bytes::from(forged_head)).await.unwrap();
        check("stream-head-mac-invalid").await;
        store.put(&hk, head_bytes.clone()).await.unwrap();
        let rogue_hk = head_file_key("pod-rogue");
        store.put(&rogue_hk, head_bytes).await.unwrap();
        check("stream-head-mac-invalid").await;
        store.delete(&rogue_hk).await.unwrap();

        store
            .put(
                &format!("{AUDIT_PREFIX}/notes.txt"),
                Bytes::from_static(b"x"),
            )
            .await
            .unwrap();
        check("unexpected-object").await;
        store
            .delete(&format!("{AUDIT_PREFIX}/notes.txt"))
            .await
            .unwrap();

        // Batch 1's bytes under batch 2's key: its seal names seq 1.
        let (b1, _) = store.get(&k1).await.unwrap().unwrap();
        let (b2, _) = store.get(&k2).await.unwrap().unwrap();
        store.put(&k2, b1.clone()).await.unwrap();
        check("batch-mac-invalid").await;
        // Not UTF-8, no seal line, or a seal of the wrong kind.
        for bad in [
            Bytes::from_static(&[0xff, 0xfe, b'\n']),
            Bytes::from_static(b"{\"v\":1}\n"),
            Bytes::from(String::from_utf8(b1.to_vec()).unwrap().replacen(
                "\"kind\":\"seal\"",
                "\"kind\":\"sealed\"",
                1,
            )),
        ] {
            store.put(&k2, bad).await.unwrap();
            check("batch-corrupt").await;
        }
        store.put(&k2, b2).await.unwrap();
        assert!(verify_audit_log(&store, &key).await.unwrap().is_clean());
    }
}
