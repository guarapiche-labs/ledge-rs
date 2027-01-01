//! Staging compaction (design 0026, #39): fold a sealed staging token's
//! individual record objects into sorted, checksummed JSONL segments plus an
//! index under `_ledge/staging-compact/<token>/<run_id>/`.
//!
//! Raw records under `_ledge/staging/<token>/` are never deleted by compaction,
//! so older readers and GC marking keep working unchanged.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};

use super::{
    MERGE_ATTEMPTS, Repository, STAGING_CONCURRENCY, backoff, from_json, new_token,
    staging_compact_index_key, staging_compact_run_prefix, staging_compact_segment_key,
    staging_prefix, to_json,
};
use crate::cache::CompactEntries;
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::model::StagedRecord;

/// Format version of `index.json`.
pub(crate) const COMPACT_INDEX_VERSION: u32 = 1;
/// Maximum number of records in a single compacted segment.
pub(super) const COMPACT_SEGMENT_MAX_RECORDS: usize = 10_000;
/// Maximum encoded size in bytes of a single compacted segment (4 MiB).
pub(super) const COMPACT_SEGMENT_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Index object stored at `_ledge/staging-compact/<token>/<run_id>/index.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CompactIndex {
    pub v: u32,
    pub records: usize,
    pub segments: Vec<CompactSegmentRef>,
}

/// Metadata for one sorted JSONL segment within a compaction run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CompactSegmentRef {
    pub key: String,
    pub first: String,
    pub last: String,
    pub count: usize,
    pub blake3: String,
}

/// A built segment ready to be uploaded.
struct BuiltSegment {
    meta: CompactSegmentRef,
    bytes: Bytes,
}

/// Parse a 64-character lowercase hex BLAKE3 digest into raw bytes.
fn parse_blake3(hex: &str, key: &str) -> Result<[u8; 32]> {
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::corrupt(key, "invalid blake3 digest"));
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let byte_hex = &hex[i * 2..i * 2 + 2];
        *slot = u8::from_str_radix(byte_hex, 16)
            .map_err(|_| Error::corrupt(key, "invalid blake3 digest hex"))?;
    }
    Ok(out)
}

/// Decode a JSONL segment's bytes into strictly sorted `(path, entry)` pairs.
pub(super) fn decode_segment(bytes: &[u8], key: &str) -> Result<CompactEntries> {
    let mut out = Vec::new();
    let mut prev: Option<String> = None;
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let rec: StagedRecord = from_json(line, key)?;
        if let Some(p) = &prev
            && rec.path <= *p
        {
            return Err(Error::corrupt(key, "segment records not strictly sorted"));
        }
        prev = Some(rec.path.clone());
        out.push((rec.path, rec.entry));
    }
    Ok(out)
}

/// Pack sorted `(path, entry)` records into JSONL segments bounded by
/// [`COMPACT_SEGMENT_MAX_RECORDS`] and [`COMPACT_SEGMENT_MAX_BYTES`].
fn build_segments(
    records: BTreeMap<String, Option<Entry>>,
    token: &str,
    run_id: &str,
) -> (Vec<BuiltSegment>, usize) {
    let total = records.len();
    let mut built = Vec::new();
    let mut buf = Vec::new();
    let mut first: Option<String> = None;
    let mut last: Option<String> = None;
    let mut count = 0usize;

    let flush = |built: &mut Vec<BuiltSegment>,
                 buf: &mut Vec<u8>,
                 first: &mut Option<String>,
                 last: &mut Option<String>,
                 count: &mut usize| {
        if *count == 0 {
            return;
        }
        let bytes = Bytes::from(std::mem::take(buf));
        let blake3 = blake3::hash(&bytes).to_hex().to_string();
        let seq = built.len();
        built.push(BuiltSegment {
            meta: CompactSegmentRef {
                key: staging_compact_segment_key(token, run_id, seq),
                first: first.take().unwrap_or_default(),
                last: last.take().unwrap_or_default(),
                count: *count,
                blake3,
            },
            bytes,
        });
        *count = 0;
    };

    for (path, entry) in records {
        let mut line = serde_json::to_vec(&StagedRecord {
            path: path.clone(),
            entry,
        })
        .expect("serializable");
        line.push(b'\n');

        if count > 0
            && (count >= COMPACT_SEGMENT_MAX_RECORDS
                || buf.len() + line.len() > COMPACT_SEGMENT_MAX_BYTES)
        {
            flush(&mut built, &mut buf, &mut first, &mut last, &mut count);
        }

        if first.is_none() {
            first = Some(path.clone());
        }
        last = Some(path);
        buf.extend_from_slice(&line);
        count += 1;
    }
    flush(&mut built, &mut buf, &mut first, &mut last, &mut count);
    (built, total)
}

/// Whether a segment spanning `[first, last]` can contain any key starting with `prefix`.
fn segment_overlaps_prefix(seg: &CompactSegmentRef, prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    !(seg.last.as_str() < prefix || (!seg.first.starts_with(prefix) && seg.first.as_str() > prefix))
}

impl Repository {
    /// Fold sealed staging tokens on `branch` into sorted segments (design 0026).
    ///
    /// If the branch's current staging token has uncommitted records, it is
    /// sealed first so its record set is final. Every uncompacted sealed token
    /// is then read, written into immutable segments and an index under
    /// `_ledge/staging-compact/<token>/<run_id>/`, and recorded in
    /// `BranchState.compacted` via compare-and-swap after re-verifying that
    /// none of its raw records were removed by a concurrent `reset`.
    pub async fn compact(&self, branch: &str) -> Result<()> {
        self.ensure_unprotected(branch).await?;
        let (mut state, _) = self.branch(branch).await?;

        // Step 1: seal the current token if it has any records.
        let current_has_records = !self
            .inner
            .store
            .list(&staging_prefix(&state.staging))
            .await?
            .is_empty();
        if current_has_records {
            state = self.seal_branch(branch).await?;
        }

        let to_compact: Vec<String> = state
            .sealed
            .iter()
            .filter(|t| !state.compacted.contains_key(*t))
            .cloned()
            .collect();

        for token in to_compact {
            self.compact_token(branch, &token).await?;
        }
        Ok(())
    }

    /// Seal `branch`'s current staging token into `sealed`, returning the new state.
    async fn seal_branch(&self, branch: &str) -> Result<crate::model::BranchState> {
        for attempt in 0..MERGE_ATTEMPTS {
            if attempt > 0 {
                backoff(attempt).await;
            }
            let (s, v) = self.branch(branch).await?;
            let mut next = s.clone();
            next.sealed.insert(0, s.staging.clone());
            next.staging = new_token();
            next.seq += 1;
            if self.cas_branch(branch, &next, &v).await?.is_some() {
                return Ok(next);
            }
        }
        Err(Error::ConcurrentUpdate(branch.into()))
    }

    /// Compact one sealed `token` on `branch` (design 0026, steps 2–4).
    async fn compact_token(&self, branch: &str, token: &str) -> Result<()> {
        // Step 2: read all raw records under the sealed token.
        let keys = self.inner.store.list(&staging_prefix(token)).await?;
        if keys.is_empty() {
            return Ok(());
        }
        let built_keys: HashSet<String> = keys.iter().cloned().collect();
        let store = &self.inner.store;
        let recs: Vec<Option<StagedRecord>> =
            futures::stream::iter(keys.into_iter().map(|k| async move {
                match store.get(&k).await? {
                    Some((b, _)) => from_json::<StagedRecord>(&b, &k).map(Some),
                    None => Ok(None),
                }
            }))
            .buffer_unordered(STAGING_CONCURRENCY)
            .try_collect()
            .await?;

        // If any listed key vanished while reading, a concurrent `reset` (or GC
        // of a dead token) deleted it: abandon this token cleanly.
        let mut records = BTreeMap::new();
        for rec in recs {
            let Some(rec) = rec else {
                return Ok(());
            };
            records.insert(rec.path, rec.entry);
        }

        // Step 3: write immutable segments, then the index, under a fresh run id.
        let run_id = new_token();
        let (segments, total_records) = build_segments(records, token, &run_id);
        let metas: Vec<CompactSegmentRef> = segments.iter().map(|s| s.meta.clone()).collect();
        futures::stream::iter(segments.into_iter().map(|seg| async move {
            store.put_if_absent(&seg.meta.key, seg.bytes).await?;
            Ok::<_, Error>(())
        }))
        .buffer_unordered(STAGING_CONCURRENCY)
        .try_collect::<Vec<()>>()
        .await?;

        let index = CompactIndex {
            v: COMPACT_INDEX_VERSION,
            records: total_records,
            segments: metas,
        };
        store
            .put_if_absent(&staging_compact_index_key(token, &run_id), to_json(&index))
            .await?;

        // Step 4: mark the token compacted on the branch.
        for attempt in 0..MERGE_ATTEMPTS {
            if attempt > 0 {
                backoff(attempt).await;
            }
            // 4.1: read branch state and version.
            let (cur, ver) = self.branch(branch).await?;
            if !cur.sealed.iter().any(|t| t == token) || cur.compacted.contains_key(token) {
                return Ok(());
            }
            // 4.2: re-list raw records; if any we built from is gone, a reset ran.
            let current_keys: HashSet<String> = store
                .list(&staging_prefix(token))
                .await?
                .into_iter()
                .collect();
            if !built_keys.is_subset(&current_keys) {
                return Ok(());
            }
            // 4.3: CAS the branch adding token -> run_id to `compacted`.
            let mut next = cur;
            next.compacted.insert(token.to_owned(), run_id.clone());
            next.seq += 1;
            if self.cas_branch(branch, &next, &ver).await?.is_some() {
                return Ok(());
            }
        }
        Err(Error::ConcurrentUpdate(branch.into()))
    }

    /// Load a compacted token's index (cached per repository namespace).
    pub(super) async fn load_compact_index(
        &self,
        token: &str,
        run_id: &str,
    ) -> Result<Arc<CompactIndex>> {
        let cache_key = format!("{token}/{run_id}");
        if let Some(idx) = self.inner.cache.compact_index(self.inner.ns, &cache_key) {
            return Ok(idx);
        }
        let key = staging_compact_index_key(token, run_id);
        let (bytes, _) = self
            .inner
            .store
            .get(&key)
            .await?
            .ok_or_else(|| Error::corrupt(&key, "missing compaction index"))?;
        let idx: CompactIndex = from_json(&bytes, &key)?;
        if idx.v != COMPACT_INDEX_VERSION {
            return Err(Error::corrupt(
                &key,
                format!("unsupported compaction index version {}", idx.v),
            ));
        }
        let run_prefix = staging_compact_run_prefix(token, run_id);
        let mut prev_last: Option<&str> = None;
        for seg in &idx.segments {
            if !seg.key.starts_with(&run_prefix) {
                return Err(Error::corrupt(&key, "segment key outside compaction run"));
            }
            if let Some(prev) = prev_last
                && seg.first.as_str() <= prev
            {
                return Err(Error::corrupt(&key, "segments out of order or overlapping"));
            }
            prev_last = Some(&seg.last);
        }
        let idx = Arc::new(idx);
        self.inner
            .cache
            .put_compact_index(self.inner.ns, cache_key, idx.clone());
        Ok(idx)
    }

    /// Load and verify one compacted segment (cached by its BLAKE3 digest).
    pub(super) async fn load_compact_segment(
        &self,
        seg: &CompactSegmentRef,
    ) -> Result<Arc<CompactEntries>> {
        let want = parse_blake3(&seg.blake3, &seg.key)?;
        if let Some(entries) = self.inner.cache.compact_segment(self.inner.ns, &want) {
            return Ok(entries);
        }
        let (bytes, _) = self
            .inner
            .store
            .get(&seg.key)
            .await?
            .ok_or_else(|| Error::corrupt(&seg.key, "missing compaction segment"))?;
        let got = blake3::hash(&bytes);
        if got.as_bytes() != &want {
            return Err(Error::corrupt(&seg.key, "segment blake3 mismatch"));
        }
        let entries = Arc::new(decode_segment(&bytes, &seg.key)?);
        self.inner
            .cache
            .put_compact_segment(self.inner.ns, want, entries.clone());
        Ok(entries)
    }

    /// Point lookup for `path` in one compacted token.
    pub(super) async fn lookup_compacted(
        &self,
        token: &str,
        run_id: &str,
        path: &str,
    ) -> Result<Option<Option<Entry>>> {
        let index = self.load_compact_index(token, run_id).await?;
        let idx = index.segments.partition_point(|s| s.last.as_str() < path);
        let Some(seg) = index.segments.get(idx) else {
            return Ok(None);
        };
        if seg.first.as_str() > path {
            return Ok(None);
        }
        let entries = self.load_compact_segment(seg).await?;
        Ok(entries
            .binary_search_by(|(p, _)| p.as_str().cmp(path))
            .ok()
            .map(|i| entries[i].1.clone()))
    }

    /// Read all records from one compacted token that overlap `prefix` (or all
    /// records if `prefix` is `None` or empty).
    pub(super) async fn read_compacted_token(
        &self,
        token: &str,
        run_id: &str,
        prefix: Option<&str>,
    ) -> Result<CompactEntries> {
        let index = self.load_compact_index(token, run_id).await?;
        let prefix = prefix.unwrap_or("");
        let matching: Vec<CompactSegmentRef> = index
            .segments
            .iter()
            .filter(|s| segment_overlaps_prefix(s, prefix))
            .cloned()
            .collect();
        let chunks: Vec<Arc<CompactEntries>> = futures::stream::iter(
            matching
                .into_iter()
                .map(|seg| async move { self.load_compact_segment(&seg).await }),
        )
        .buffer_unordered(STAGING_CONCURRENCY)
        .try_collect()
        .await?;
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend(
                chunk
                    .iter()
                    .filter(|(p, _)| prefix.is_empty() || p.starts_with(prefix))
                    .cloned(),
            );
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_blake3_rejects_utf8_and_plus_sign() {
        let mut multibyte = "é".repeat(32); // 64 bytes, 32 chars
        assert_eq!(multibyte.len(), 64);
        assert!(parse_blake3(&multibyte, "k").is_err());

        multibyte = format!("+a{}", "0".repeat(62));
        assert!(parse_blake3(&multibyte, "k").is_err());

        let upper = "A".repeat(64);
        assert!(parse_blake3(&upper, "k").is_err());

        let valid = "0123456789abcdef".repeat(4);
        assert!(parse_blake3(&valid, "k").is_ok());
    }
}
