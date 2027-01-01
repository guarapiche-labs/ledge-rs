//! Commits: writing and reading commit objects, the first-parent log, the
//! batch path (`commit_changes`) and committing staged changes (`commit`,
//! the seal and rebase protocol of design 0001).

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{
    FORMAT, MERGE_ATTEMPTS, Repository, backoff, commit_key, from_json, new_token, now_ms, to_json,
    validate_entry, validate_path,
};
use futures::{StreamExt, TryStreamExt};

use super::ExpectedHead;
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::{CommitId, TreeId};
use crate::model::Commit;

/// Paths looked up at once by the expected-head check (design 0017).
const CHECK_CONCURRENCY: usize = 32;

impl Repository {
    pub(super) async fn write_commit(&self, c: Commit) -> Result<CommitId> {
        let (id, bytes, _) = self.seal_commit(c);
        self.inner
            .store
            .put_if_absent(&commit_key(&id), bytes)
            .await?;
        Ok(id)
    }

    /// A commit as it will be stored: author normalized, signed if this
    /// repository signs, encoded. Returns its id, bytes and final form;
    /// nothing is stored (the merge queue stores a batch's commits at once).
    pub(super) fn seal_commit(&self, mut c: Commit) -> (CommitId, bytes::Bytes, Commit) {
        if c.author.as_deref() == Some(c.committer.as_str()) {
            c.author = None;
        }
        if let Some(key) = &self.inner.opts.signer {
            c.signature = Some(key.sign(&c));
        }
        let bytes = to_json(&c);
        (CommitId::of(&bytes), bytes, c)
    }

    /// Read a commit.
    pub async fn commit_info(&self, id: CommitId) -> Result<Commit> {
        if let Some(c) = self.inner.cache.commit(self.inner.ns, &id) {
            return Ok((*c).clone());
        }
        let key = commit_key(&id);
        let (bytes, _) = self
            .inner
            .store
            .get(&key)
            .await?
            .ok_or_else(|| Error::NotFound(format!("commit {id}")))?;
        if CommitId::of(&bytes) != id {
            return Err(Error::corrupt(key, "content hash mismatch"));
        }
        let c: Commit = from_json(&bytes, &key)?;
        self.inner
            .cache
            .put_commit(self.inner.ns, id, Arc::new(c.clone()));
        Ok(c)
    }

    /// First-parent history from `reference`, newest first.
    pub async fn log(&self, reference: &str, limit: usize) -> Result<Vec<(CommitId, Commit)>> {
        let mut id = self.resolve(reference).await?;
        let mut out = Vec::new();
        while out.len() < limit {
            let c = self.commit_info(id).await?;
            let next = c.parents.first().copied();
            out.push((id, c));
            match next {
                Some(p) => id = p,
                None => break,
            }
        }
        Ok(out)
    }

    /// Commit `changes` (`None` = delete) directly onto `branch` in one
    /// atomic step, bypassing staging: the batch path for writers that know
    /// their whole output, such as a pipeline run.
    ///
    /// Cost is independent of how the entries were produced: one tree apply
    /// plus one CAS, retried with backoff if the branch moves. Uncommitted
    /// changes already on the branch stay uncommitted, on top of the new head.
    ///
    /// `expected` is the head the changes are based on (design 0017). It is
    /// checked on every attempt, against the head that attempt publishes on,
    /// and fails with [`Error::HeadMoved`] if it doesn't hold:
    /// [`ExpectedHead::Paths`] if one of `changes`' paths differs between the
    /// expected commit and the head, [`ExpectedHead::Exact`] if the head is
    /// any other commit. [`ExpectedHead::Any`] doesn't check.
    pub async fn commit_changes(
        &self,
        branch: &str,
        changes: BTreeMap<String, Option<Entry>>,
        expected: ExpectedHead,
        message: &str,
        metadata: BTreeMap<String, String>,
    ) -> Result<CommitId> {
        self.ensure_unprotected(branch).await?;
        for (path, entry) in &changes {
            validate_path(path)?;
            if let Some(e) = entry {
                validate_entry(e)?;
            }
        }
        for attempt in 0..MERGE_ATTEMPTS {
            if attempt > 0 {
                backoff(attempt).await;
            }
            let (state, version) = self.branch(branch).await?;
            let head = self.commit_info(state.commit).await?;
            self.check_expected(branch, expected, state.commit, head.tree, &changes)
                .await?;
            let tree = self.inner.trees.apply(head.tree, changes.clone()).await?;
            if tree == head.tree {
                return Err(Error::NoChanges(branch.into()));
            }
            let id = self
                .write_commit(Commit {
                    format: FORMAT,
                    parents: vec![state.commit],
                    tree,
                    generation: head.generation + 1,
                    message: message.into(),
                    committer: self.identity.committer.clone(),
                    author: self.identity.author.clone(),
                    time_ms: now_ms(),
                    metadata: metadata.clone(),
                    signature: None,
                })
                .await?;
            let before = state.commit;
            let mut next = state;
            next.commit = id;
            next.seq += 1;
            if self.cas_branch(branch, &next, &version).await?.is_some() {
                let paths = self.observed().then(|| changes.keys().cloned().collect());
                self.emit_checked(
                    format!("branch:{branch}"),
                    "commit",
                    Some(before),
                    Some(id),
                    paths,
                    Some(expected),
                );
                return Ok(id);
            }
        }
        Err(Error::ConcurrentUpdate(branch.into()))
    }

    /// Design 0017: whether `changes` may be applied to the branch's `head`
    /// (with tree `head_tree`), given the head the caller `expected`. Reads
    /// only trees: one lookup per changed path in each of the two trees.
    async fn check_expected(
        &self,
        branch: &str,
        expected: ExpectedHead,
        head: CommitId,
        head_tree: TreeId,
        changes: &BTreeMap<String, Option<Entry>>,
    ) -> Result<()> {
        let (base, per_path) = match expected {
            ExpectedHead::Any => return Ok(()),
            ExpectedHead::Exact(e) => (e, false),
            ExpectedHead::Paths(e) => (e, true),
        };
        if base == head {
            return Ok(());
        }
        let moved = |paths| Error::HeadMoved {
            branch: branch.into(),
            expected: base,
            head,
            paths,
        };
        if !per_path {
            return Err(moved(Vec::new()));
        }
        // An unknown commit is `not-found`, like any ref.
        let base_tree = self.commit_info(base).await?.tree;
        if base_tree == head_tree {
            return Ok(());
        }
        let trees = &self.inner.trees;
        let paths: Vec<String> = changes.keys().cloned().collect();
        let looked_up: Vec<Option<String>> = futures::stream::iter(paths)
            .map(|path| async move {
                let (then, now) =
                    futures::try_join!(trees.get(base_tree, &path), trees.get(head_tree, &path))?;
                let same = match (&then, &now) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.same_as(b),
                    _ => false,
                };
                Ok::<_, Error>((!same).then_some(path))
            })
            .buffered(CHECK_CONCURRENCY)
            .try_collect()
            .await?;
        let moved_paths: Vec<String> = looked_up.into_iter().flatten().collect();
        if moved_paths.is_empty() {
            Ok(())
        } else {
            Err(moved(moved_paths)) // sorted: `changes` is a sorted map
        }
    }

    // ---- commit ----------------------------------------------------------

    /// Commit the uncommitted changes on `branch` (protocol: design note, "Commit").
    ///
    /// 1. **Seal**: CAS the branch to a fresh staging token, moving the old
    ///    one to `sealed`. New writes go to the fresh token from now on.
    /// 2. **Build**: read our sealed tokens, apply their records to the head
    ///    tree, write the commit.
    /// 3. **Publish**: CAS the branch to the new commit, removing the
    ///    committed tokens from `sealed`.
    /// 4. **Rebase on conflict**: if the branch moved (another commit sealed
    ///    or published, or a merge landed), re-read it, keep only *our* tokens
    ///    that are still sealed, rebuild on the new head and publish again.
    ///
    /// Tokens leave `sealed` only through a successful publish that included
    /// them, so nothing is ever lost. `sealed` is newest-first and every
    /// publish removes an oldest-first suffix, so newer writes always win.
    pub async fn commit(
        &self,
        branch: &str,
        message: &str,
        metadata: BTreeMap<String, String>,
    ) -> Result<CommitId> {
        self.ensure_unprotected(branch).await?;
        // 1. seal (retrying is safe: sealing never drops a token)
        let (mut state, mut version) = 'seal: {
            for attempt in 0..MERGE_ATTEMPTS {
                if attempt > 0 {
                    backoff(attempt).await;
                }
                let (s, v) = self.branch(branch).await?;
                let mut next = s.clone();
                next.sealed.insert(0, s.staging.clone());
                next.staging = new_token();
                next.seq += 1;
                if let Some(v2) = self.cas_branch(branch, &next, &v).await? {
                    break 'seal (next, v2);
                }
            }
            return Err(Error::ConcurrentUpdate(branch.into()));
        };
        let mine = state.sealed.clone();

        // Jittered backoff between rebases, like merge: without it two busy
        // committers can keep invalidating each other in lockstep.
        for attempt in 0..MERGE_ATTEMPTS {
            if attempt > 0 {
                backoff(attempt).await;
            }
            // Our tokens that nobody has committed yet.
            let remaining: Vec<String> = state
                .sealed
                .iter()
                .filter(|t| mine.contains(t))
                .cloned()
                .collect();
            if remaining.is_empty() {
                // A concurrent commit already published everything we sealed.
                return Ok(state.commit);
            }
            // 2. build
            let head = self.commit_info(state.commit).await?;
            let staged = self.read_staged(&remaining).await?;
            let staged_paths: Option<Vec<String>> =
                self.observed().then(|| staged.keys().cloned().collect());
            let tree = self.inner.trees.apply(head.tree, staged).await?;
            let mut publish = state.clone();
            publish.sealed.retain(|t| !remaining.contains(t));
            publish.seq += 1;
            let id = if tree == head.tree {
                None // only no-op changes: drop the tokens, keep the head
            } else {
                let id = self
                    .write_commit(Commit {
                        format: FORMAT,
                        parents: vec![state.commit],
                        tree,
                        generation: head.generation + 1,
                        message: message.into(),
                        committer: self.identity.committer.clone(),
                        author: self.identity.author.clone(),
                        time_ms: now_ms(),
                        metadata: metadata.clone(),
                        signature: None,
                    })
                    .await?;
                publish.commit = id;
                Some(id)
            };
            // 3. publish
            if self.cas_branch(branch, &publish, &version).await?.is_some() {
                // Committed tokens are now garbage; deleting them is left to GC.
                if let Some(new) = id {
                    let before = Some(state.commit);
                    self.emit(
                        format!("branch:{branch}"),
                        "commit",
                        before,
                        Some(new),
                        staged_paths,
                    );
                }
                return id.ok_or_else(|| Error::NoChanges(branch.into()));
            }
            // 4. rebase: the branch moved; start again from its current state.
            (state, version) = self.branch(branch).await?;
        }
        Err(Error::ConcurrentUpdate(branch.into()))
    }
}
