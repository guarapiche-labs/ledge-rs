//! Staging: uploading data objects, writing and deleting paths on a
//! branch's staging area (the 4-step validated protocol, design 0001), and
//! reading entries and bytes at a ref with staged changes overlaid.

use std::collections::BTreeMap;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};

use super::{
    MAX_ATTEMPTS, ObjectOptions, Repository, Resolved, STAGING_CONCURRENCY, from_json, now_ms,
    staging_key, staging_prefix, to_json, validate_entry, validate_path,
};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::CommitId;
use crate::model::{BranchState, StagedRecord};
use crate::tree::Change;

impl Repository {
    /// Upload `bytes` as a new immutable data object, without referencing it
    /// from any branch yet. Use with [`Repository::commit_changes`].
    pub async fn upload(&self, bytes: Bytes) -> Result<Entry> {
        self.upload_with(bytes, &ObjectOptions::default()).await
    }

    /// Like [`Repository::upload`], with a content type and user metadata.
    pub async fn upload_with(&self, bytes: Bytes, opts: &ObjectOptions) -> Result<Entry> {
        let id = ulid::Ulid::generate().to_string().to_lowercase();
        let shard = &blake3::hash(id.as_bytes()).to_hex()[..2];
        let address = format!("data/{shard}/{id}");
        let entry = Entry {
            checksum: blake3::hash(&bytes).to_hex().to_string(),
            size: bytes.len() as u64,
            address: address.clone(),
            content_type: opts.content_type.clone(),
            mtime_ms: now_ms(),
            metadata: opts.metadata.clone(),
        };
        self.inner.store.put(&address, bytes).await?;
        Ok(entry)
    }

    /// Like [`Repository::upload_with`], from a byte stream: constant memory
    /// for any size (multipart above 8 MiB), checksum computed on the way.
    pub async fn upload_stream<S>(&self, body: S, opts: &ObjectOptions) -> Result<Entry>
    where
        S: futures::Stream<Item = std::io::Result<Bytes>> + Unpin + Send,
    {
        let id = ulid::Ulid::generate().to_string().to_lowercase();
        let shard = &blake3::hash(id.as_bytes()).to_hex()[..2];
        let address = format!("data/{shard}/{id}");
        let (size, hash) = self.inner.store.put_stream(&address, body).await?;
        Ok(Entry {
            checksum: hash.to_hex().to_string(),
            size,
            address,
            content_type: opts.content_type.clone(),
            mtime_ms: now_ms(),
            metadata: opts.metadata.clone(),
        })
    }

    /// Like [`Repository::put_with`], from a byte stream.
    pub async fn put_stream<S>(
        &self,
        branch: &str,
        path: &str,
        body: S,
        opts: &ObjectOptions,
    ) -> Result<Entry>
    where
        S: futures::Stream<Item = std::io::Result<Bytes>> + Unpin + Send,
    {
        validate_path(path)?;
        self.ensure_unprotected(branch).await?; // before uploading anything
        self.branch(branch).await?;
        let entry = self.upload_stream(body, opts).await?;
        self.stage(branch, path, Some(entry.clone())).await?;
        Ok(entry)
    }

    /// Write `bytes` to `path` on `branch` (uncommitted until [`Repository::commit`]).
    pub async fn put(&self, branch: &str, path: &str, bytes: Bytes) -> Result<Entry> {
        self.put_with(branch, path, bytes, &ObjectOptions::default())
            .await
    }

    /// Like [`Repository::put`], with a content type and user metadata.
    pub async fn put_with(
        &self,
        branch: &str,
        path: &str,
        bytes: Bytes,
        opts: &ObjectOptions,
    ) -> Result<Entry> {
        validate_path(path)?;
        self.ensure_unprotected(branch).await?; // before uploading anything
        // Data first: a staged record must never point at missing bytes.
        let entry = self.upload_with(bytes, opts).await?;
        self.stage(branch, path, Some(entry.clone())).await?;
        Ok(entry)
    }

    /// Record an entry whose bytes are already stored at `entry.address`
    /// (e.g. uploaded directly to the object store).
    pub async fn put_entry(&self, branch: &str, path: &str, entry: Entry) -> Result<()> {
        validate_path(path)?;
        validate_entry(&entry)?;
        self.stage(branch, path, Some(entry)).await
    }

    /// Delete `path` on `branch` (uncommitted until [`Repository::commit`]).
    pub async fn delete(&self, branch: &str, path: &str) -> Result<()> {
        validate_path(path)?;
        self.stage(branch, path, None).await
    }

    /// The staging write protocol (design note, section "Writes"):
    ///
    /// 1. read the branch, note its current token `T`;
    /// 2. write the record under `T` (last writer wins per path);
    /// 3. re-read the branch: if `T` is still current, the write is
    ///    guaranteed to be seen by any commit that seals `T` later, so it is
    ///    acknowledged. Otherwise a commit may have missed it: retry on the
    ///    new token. Re-writing an already-committed record is a no-op.
    pub(super) async fn stage(&self, branch: &str, path: &str, entry: Option<Entry>) -> Result<()> {
        self.ensure_unprotected(branch).await?;
        let record = to_json(&StagedRecord {
            path: path.into(),
            entry,
        });
        for _ in 0..MAX_ATTEMPTS {
            let (state, _) = self.branch(branch).await?;
            let token = state.staging;
            self.inner
                .store
                .put(&staging_key(&token, path), record.clone())
                .await?;
            if self.inner.opts.unsafe_skip_write_validation {
                return Ok(());
            }
            let (now, _) = self.branch(branch).await?;
            if now.staging == token {
                return Ok(());
            }
        }
        Err(Error::ConcurrentUpdate(branch.into()))
    }

    // ---- staging: reads --------------------------------------------------

    async fn staged_lookup(
        &self,
        state: &BranchState,
        path: &str,
    ) -> Result<Option<Option<Entry>>> {
        for token in state.tokens() {
            if let Some(run_id) = state.compacted.get(&token) {
                if let Some(entry) = self.lookup_compacted(&token, run_id, path).await? {
                    return Ok(Some(entry));
                }
                continue;
            }
            let key = staging_key(&token, path);
            if let Some((b, _)) = self.inner.store.get(&key).await? {
                let rec: StagedRecord = from_json(&b, &key)?;
                return Ok(Some(rec.entry));
            }
        }
        Ok(None)
    }

    /// All raw records under `tokens` (newest first); newer tokens win.
    /// Bypasses compaction segments (used by `gc` and `reset` of a prefix).
    pub(super) async fn read_staged_raw(
        &self,
        tokens: &[String],
    ) -> Result<BTreeMap<String, Option<Entry>>> {
        let mut out = BTreeMap::new();
        for token in tokens.iter().rev() {
            let keys = self.inner.store.list(&staging_prefix(token)).await?;
            // A record listed but gone by the time we read it was removed by
            // `reset` or by GC of a dead token: treat it as absent.
            let recs: Vec<Option<StagedRecord>> =
                futures::stream::iter(keys.into_iter().map(|k| async move {
                    match self.inner.store.get(&k).await? {
                        Some((b, _)) => from_json::<StagedRecord>(&b, &k).map(Some),
                        None => Ok(None),
                    }
                }))
                .buffer_unordered(STAGING_CONCURRENCY)
                .try_collect()
                .await?;
            for r in recs.into_iter().flatten() {
                out.insert(r.path, r.entry);
            }
        }
        Ok(out)
    }

    /// All records under `tokens` (newest first); newer tokens win. Uses
    /// compacted segments (design 0026) when `compacted` has a run id for a
    /// token, and restricts segment reads when `prefix` is given.
    pub(super) async fn read_staged(
        &self,
        tokens: &[String],
        compacted: &BTreeMap<String, String>,
        prefix: Option<&str>,
    ) -> Result<BTreeMap<String, Option<Entry>>> {
        let mut out = BTreeMap::new();
        for token in tokens.iter().rev() {
            if let Some(run_id) = compacted.get(token) {
                for (path, entry) in self.read_compacted_token(token, run_id, prefix).await? {
                    out.insert(path, entry);
                }
                continue;
            }
            for (path, entry) in self.read_staged_raw(std::slice::from_ref(token)).await? {
                out.insert(path, entry);
            }
        }
        Ok(out)
    }

    /// Entry at `path` on `reference` (branch: including uncommitted changes).
    pub async fn stat(&self, reference: &str, path: &str) -> Result<Option<Entry>> {
        validate_path(path)?;
        match self.resolve_full(reference).await? {
            Resolved::Branch(state) => {
                if let Some(staged) = self.staged_lookup(&state, path).await? {
                    return Ok(staged);
                }
                let c = self.commit_info(state.commit).await?;
                self.inner.trees.get(c.tree, path).await
            }
            Resolved::Commit(id) => {
                let c = self.commit_info(id).await?;
                self.inner.trees.get(c.tree, path).await
            }
        }
    }

    /// Resolve `paths` against `reference` once (branch: including uncommitted
    /// changes), preserving input order in `found` and `missing`.
    pub async fn resolve_entries(
        &self,
        reference: &str,
        paths: &[String],
    ) -> Result<(CommitId, Vec<(String, Entry)>, Vec<String>)> {
        for p in paths {
            validate_path(p)?;
        }
        let (commit, tree, staged_state) = match self.resolve_full(reference).await? {
            Resolved::Branch(state) => {
                let commit = state.commit;
                let tree = self.commit_info(commit).await?.tree;
                (commit, tree, Some(state))
            }
            Resolved::Commit(id) => {
                let tree = self.commit_info(id).await?.tree;
                (id, tree, None)
            }
        };
        let state_ref = staged_state.as_ref();
        let resolved: Vec<(String, Option<Entry>)> =
            futures::stream::iter(paths.iter().cloned().map(|path| async move {
                let entry = if let Some(state) = state_ref
                    && let Some(staged) = self.staged_lookup(state, &path).await?
                {
                    staged
                } else {
                    self.inner.trees.get(tree, &path).await?
                };
                Ok::<_, Error>((path, entry))
            }))
            .buffered(STAGING_CONCURRENCY)
            .try_collect()
            .await?;
        let mut found = Vec::new();
        let mut missing = Vec::new();
        for (path, entry) in resolved {
            match entry {
                Some(e) => found.push((path, e)),
                None => missing.push(path),
            }
        }
        Ok((commit, found, missing))
    }

    /// Validate that `entry.address` points strictly inside this repository's
    /// `data/<xx>/<id>` area and return its full object-store [`object_store::path::Path`].
    pub fn data_object_path(&self, entry: &Entry) -> Result<object_store::path::Path> {
        validate_entry(entry)?;
        Ok(self.inner.store.object_path(&entry.address))
    }

    /// Bytes at `path` on `reference`, or `None` if absent.
    pub async fn get(&self, reference: &str, path: &str) -> Result<Option<Bytes>> {
        let Some(entry) = self.stat(reference, path).await? else {
            return Ok(None);
        };
        let Some((b, _)) = self.inner.store.get(&entry.address).await? else {
            return Err(self.missing_data(reference, path, &entry.address).await);
        };
        Ok(Some(b))
    }

    /// Entry and a stream of the bytes at `path` on `reference`, or `None`.
    pub async fn read_stream(
        &self,
        reference: &str,
        path: &str,
    ) -> Result<Option<(Entry, futures::stream::BoxStream<'static, Result<Bytes>>)>> {
        let Some(entry) = self.stat(reference, path).await? else {
            return Ok(None);
        };
        let Some((_, stream)) = self.inner.store.get_stream(&entry.address).await? else {
            return Err(self.missing_data(reference, path, &entry.address).await);
        };
        Ok(Some((entry, stream)))
    }

    /// Entry, resolved range and a stream of the bytes `range` of `path` on
    /// `reference`, or `None` if there is no such object. A range outside
    /// the object is [`Error::RangeNotSatisfiable`] (see [`ByteRange::resolve`](crate::ByteRange::resolve)).
    pub async fn read_range(
        &self,
        reference: &str,
        path: &str,
        range: crate::ByteRange,
    ) -> Result<
        Option<(
            Entry,
            std::ops::Range<u64>,
            futures::stream::BoxStream<'static, Result<Bytes>>,
        )>,
    > {
        let Some(entry) = self.stat(reference, path).await? else {
            return Ok(None);
        };
        let r = range.resolve(entry.size)?;
        let Some(stream) = self
            .inner
            .store
            .get_range_stream(&entry.address, r.clone())
            .await?
        else {
            return Err(self.missing_data(reference, path, &entry.address).await);
        };
        Ok(Some((entry, r, stream)))
    }

    /// The bytes `range` of `path` on `reference`, or `None` if absent.
    pub async fn get_range(
        &self,
        reference: &str,
        path: &str,
        range: crate::ByteRange,
    ) -> Result<Option<Bytes>> {
        let Some((_, r, stream)) = self.read_range(reference, path, range).await? else {
            return Ok(None);
        };
        let mut buf = Vec::with_capacity(usize::try_from(r.end - r.start).unwrap_or(0));
        let mut stream = stream;
        while let Some(chunk) = stream.try_next().await? {
            buf.extend_from_slice(&chunk);
        }
        Ok(Some(Bytes::from(buf)))
    }

    /// Entries under `prefix` on `reference` (branch: including uncommitted changes).
    pub async fn list(&self, reference: &str, prefix: &str) -> Result<Vec<(String, Entry)>> {
        let (tree, staged) = match self.resolve_full(reference).await? {
            Resolved::Branch(state) => {
                let c = self.commit_info(state.commit).await?;
                (
                    c.tree,
                    self.read_staged(&state.tokens(), &state.compacted, Some(prefix))
                        .await?,
                )
            }
            Resolved::Commit(id) => (self.commit_info(id).await?.tree, BTreeMap::new()),
        };
        let mut merged: BTreeMap<String, Entry> = self
            .inner
            .trees
            .scan(tree, prefix)
            .await?
            .into_iter()
            .collect();
        for (k, e) in staged.into_iter().filter(|(k, _)| k.starts_with(prefix)) {
            match e {
                Some(e) => merged.insert(k, e),
                None => merged.remove(&k),
            };
        }
        Ok(merged.into_iter().collect())
    }

    /// Uncommitted changes on `branch`, relative to its head commit.
    pub async fn uncommitted(&self, branch: &str) -> Result<Vec<Change>> {
        let (state, _) = self.branch(branch).await?;
        self.uncommitted_at(&state).await
    }

    /// Whether a branch in `state` has uncommitted changes (merges refuse it).
    pub(super) async fn is_dirty(&self, state: &BranchState) -> Result<bool> {
        Ok(!self.uncommitted_at(state).await?.is_empty())
    }

    async fn uncommitted_at(&self, state: &BranchState) -> Result<Vec<Change>> {
        let tree = self.commit_info(state.commit).await?.tree;
        let staged = self
            .read_staged(&state.tokens(), &state.compacted, None)
            .await?;
        let mut out = Vec::new();
        for (path, right) in staged {
            let left = self.inner.trees.get(tree, &path).await?;
            let same = match (&left, &right) {
                (Some(a), Some(b)) => a.same_as(b),
                (None, None) => true,
                _ => false,
            };
            if !same {
                out.push(Change { path, left, right });
            }
        }
        Ok(out)
    }
}
