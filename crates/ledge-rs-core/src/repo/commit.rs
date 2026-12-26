//! Commits: writing and reading commit objects, the first-parent log, the
//! batch path (`commit_changes`) and committing staged changes (`commit`,
//! the seal and rebase protocol of design 0001).

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{
    FORMAT, MERGE_ATTEMPTS, Repository, backoff, commit_key, from_json, new_token, now_ms, to_json,
    validate_entry, validate_path,
};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::CommitId;
use crate::model::Commit;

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
    pub async fn commit_changes(
        &self,
        branch: &str,
        changes: BTreeMap<String, Option<Entry>>,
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
                self.emit(
                    format!("branch:{branch}"),
                    "commit",
                    Some(before),
                    Some(id),
                    paths,
                );
                return Ok(id);
            }
        }
        Err(Error::ConcurrentUpdate(branch.into()))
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
    ///
    /// A concurrent commit may publish changes staged here before this call,
    /// possibly including the caller's own (design 0018): the result then
    /// says [`combined`](Committed::combined), and a `commit-combined` audit
    /// event is emitted. That is a success, never a silent one.
    pub async fn commit(
        &self,
        branch: &str,
        message: &str,
        metadata: BTreeMap<String, String>,
    ) -> Result<Committed> {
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
        // The token sealed by this call (`sealed` is newest-first).
        let own_token = mine[0].clone();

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
                // A concurrent commit already published everything we sealed:
                // our changes are in the head's history (design 0018).
                self.emit_combined(branch, state.commit, &own_token);
                return Ok(Committed {
                    id: state.commit,
                    combined: true,
                });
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
                // Tokens of `mine` that another commit published (design 0018).
                let combined = remaining.len() < mine.len();
                let id = match id {
                    Some(new) => {
                        self.emit(
                            format!("branch:{branch}"),
                            "commit",
                            Some(state.commit),
                            Some(new),
                            staged_paths,
                        );
                        new
                    }
                    // Nothing left to change, but another commit published
                    // changes staged before ours: committed, combined.
                    None if combined => state.commit,
                    None => return Err(Error::NoChanges(branch.into())),
                };
                if combined {
                    self.emit_combined(branch, id, &own_token);
                }
                return Ok(Committed { id, combined });
            }
            // 4. rebase: the branch moved; start again from its current state.
            (state, version) = self.branch(branch).await?;
        }
        Err(Error::ConcurrentUpdate(branch.into()))
    }
}

/// What [`Repository::commit`] did (design 0018).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Committed {
    /// The commit that now holds the caller's changes: its own new commit,
    /// or, when they were combined into another one, the branch head seen at
    /// that moment (the changes are in its history).
    pub id: CommitId,
    /// Another commit published changes staged on this branch before this
    /// one, possibly including the caller's own: their message, author and
    /// metadata may not be in history. Can be a false positive for the
    /// caller's own changes, never a false negative.
    pub combined: bool,
}

impl Repository {
    /// The `commit-combined` audit event (design 0018): `id` holds changes
    /// staged under `token` that another commit published.
    fn emit_combined(&self, branch: &str, id: CommitId, token: &str) {
        self.emit_with(
            format!("branch:{branch}"),
            "commit-combined",
            Some(id),
            Some(id),
            None,
            |e| e.token = Some(token.to_owned()),
        );
    }
}
