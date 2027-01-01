//! Resetting and reverting branches: discarding uncommitted changes,
//! moving a branch to another commit (`reset_hard`), and committing the
//! inverse of a commit (`revert`), refusing retired commits (design 0016).

use std::collections::{BTreeMap, BTreeSet};

use super::recovery::TombstoneKind;
use super::{
    FORMAT, MAX_ATTEMPTS, MERGE_ATTEMPTS, MergeStrategy, Repository, ResetScope, backoff,
    new_token, now_ms, staging_key, validate_path,
};
use crate::error::{Error, Result};
use crate::id::CommitId;
use crate::model::{BranchState, Commit};

impl Repository {
    /// Discard uncommitted changes on `branch` (all of them, under a prefix,
    /// or one path). Committed history is not touched.
    ///
    /// `All` swaps in a fresh staging token and drops the sealed ones; a
    /// commit racing with it finds its tokens gone and commits nothing.
    pub async fn reset(&self, branch: &str, scope: ResetScope) -> Result<()> {
        self.ensure_unprotected(branch).await?;
        match scope {
            ResetScope::All => {
                for _ in 0..MAX_ATTEMPTS {
                    let (s, v) = self.branch(branch).await?;
                    let next = BranchState {
                        commit: s.commit,
                        staging: new_token(),
                        sealed: vec![],
                        seq: s.seq + 1,
                    };
                    if self.cas_branch(branch, &next, &v).await?.is_some() {
                        let at = Some(s.commit);
                        self.emit(format!("branch:{branch}"), "reset", at, at, None);
                        return Ok(());
                    }
                }
                Err(Error::ConcurrentUpdate(branch.into()))
            }
            ResetScope::Path(path) => {
                validate_path(&path)?;
                let (s, _) = self.branch(branch).await?;
                let mut dropped = BTreeSet::new();
                let done = self.drop_staged_path(&s, &path, &mut dropped).await;
                self.emit_partial_reset(branch, s.commit, dropped);
                done
            }
            ResetScope::Prefix(prefix) => {
                let (s, _) = self.branch(branch).await?;
                let mut dropped = BTreeSet::new();
                let done = self.drop_staged_prefix(&s, &prefix, &mut dropped).await;
                self.emit_partial_reset(branch, s.commit, dropped);
                done
            }
        }
    }

    /// Delete the staged records of `path`, noting it in `dropped` if there
    /// were any. Whether there were is only looked up for the audit log.
    async fn drop_staged_path(
        &self,
        state: &BranchState,
        path: &str,
        dropped: &mut BTreeSet<String>,
    ) -> Result<()> {
        for token in state.tokens() {
            let key = staging_key(&token, path);
            let was_staged = self.observed() && self.inner.store.exists(&key).await?;
            self.inner.store.delete(&key).await?;
            if was_staged {
                dropped.insert(path.to_owned());
            }
        }
        Ok(())
    }

    /// Delete the staged records of every path under `prefix`, noting each
    /// in `dropped`.
    async fn drop_staged_prefix(
        &self,
        state: &BranchState,
        prefix: &str,
        dropped: &mut BTreeSet<String>,
    ) -> Result<()> {
        for token in state.tokens() {
            let staged = self.read_staged(std::slice::from_ref(&token)).await?;
            for path in staged.into_keys().filter(|p| p.starts_with(prefix)) {
                self.inner.store.delete(&staging_key(&token, &path)).await?;
                dropped.insert(path);
            }
        }
        Ok(())
    }

    /// The audit event of a reset of one path or a prefix (#387): the branch
    /// didn't move, but uncommitted changes to `dropped` are gone. Emitted
    /// for what was dropped even if the reset then failed; nothing dropped,
    /// nothing to report.
    fn emit_partial_reset(&self, branch: &str, head: CommitId, dropped: BTreeSet<String>) {
        if !dropped.is_empty() {
            self.emit(
                format!("branch:{branch}"),
                "reset",
                Some(head),
                Some(head),
                Some(dropped.into_iter().collect()),
            );
        }
    }

    /// Point `branch` at the commit `to` resolves to and discard its
    /// uncommitted changes (git `reset --hard`). Returns that commit. The
    /// commit it moves away from stays recoverable for the recovery window
    /// (design 0024).
    pub async fn reset_hard(&self, branch: &str, to: &str) -> Result<CommitId> {
        self.ensure_unprotected(branch).await?;
        let (target, named) = self.resolve_named(to).await?;
        if !named {
            self.ensure_not_retired(target).await?;
        }
        let mut retained = None;
        for _ in 0..MAX_ATTEMPTS {
            let (s, v) = self.branch(branch).await?;
            if s.commit != target && retained != Some(s.commit) {
                // Before the branch moves away from it (design 0024).
                self.retain(TombstoneKind::ResetHard, branch, s.commit)
                    .await?;
                retained = Some(s.commit);
            }
            let next = BranchState {
                commit: target,
                staging: new_token(),
                sealed: vec![],
                seq: s.seq + 1,
            };
            if self.cas_branch(branch, &next, &v).await?.is_some() {
                // Re-check after writing (design 0016). The discarded changes
                // stay discarded: a fresh token, not the old one, which GC may
                // already count as dead.
                if self.is_retired(target).await? {
                    let back = BranchState {
                        commit: s.commit,
                        staging: new_token(),
                        sealed: vec![],
                        seq: 0,
                    };
                    self.undo_branch_move(branch, &next, back).await?;
                    return Err(Error::CommitCollected(target));
                }
                let before = Some(s.commit);
                self.emit(
                    format!("branch:{branch}"),
                    "reset-hard",
                    before,
                    Some(target),
                    None,
                );
                return Ok(target);
            }
        }
        Err(Error::ConcurrentUpdate(branch.into()))
    }

    /// Record a new commit on `branch` that undoes the changes `reference`
    /// introduced (git `revert`). For a merge commit, `parent` (1-based, git
    /// `-m`) picks the side to revert to. Fails with [`Error::Conflict`] if
    /// a path was changed again after that commit, and refuses dirty branches.
    pub async fn revert(
        &self,
        branch: &str,
        reference: &str,
        parent: Option<usize>,
    ) -> Result<CommitId> {
        self.ensure_unprotected(branch).await?;
        let (id, named) = self.resolve_named(reference).await?;
        if !named {
            self.ensure_not_retired(id).await?;
        }
        let c = self.commit_info(id).await?;
        let parent_id = match (c.parents.len(), parent) {
            (0, _) => {
                return Err(Error::invalid(
                    "ref for revert (root commit has no parent)",
                    reference,
                ));
            }
            (1, None | Some(1)) => c.parents[0],
            (n, Some(p)) if p >= 1 && p <= n => c.parents[p - 1],
            (_, None) => {
                return Err(Error::invalid(
                    "ref for revert (merge commit: pass a parent number, git -m)",
                    reference,
                ));
            }
            (_, Some(p)) => return Err(Error::invalid("parent number", p.to_string())),
        };
        let pc = self.commit_info(parent_id).await?;
        for attempt in 0..MERGE_ATTEMPTS {
            if attempt > 0 {
                backoff(attempt).await;
            }
            let (state, version) = self.branch(branch).await?;
            if !self.uncommitted(branch).await?.is_empty() {
                return Err(Error::DestinationDirty(branch.into()));
            }
            let head = self.commit_info(state.commit).await?;
            // Three-way: base = the commit, "source" = its parent (the undo), dest = branch head.
            let changes = self
                .three_way(c.tree, pc.tree, head.tree, MergeStrategy::Fail)
                .await?;
            let changed_paths: Option<Vec<String>> =
                self.observed().then(|| changes.keys().cloned().collect());
            let tree = self.inner.trees.apply(head.tree, changes).await?;
            if tree == head.tree {
                return Err(Error::NoChanges(branch.into()));
            }
            let mut metadata = BTreeMap::new();
            metadata.insert("ledge.revert".to_owned(), id.to_string());
            let new = self
                .write_commit(Commit {
                    format: FORMAT,
                    parents: vec![state.commit],
                    tree,
                    generation: head.generation + 1,
                    message: format!(
                        "Revert \"{}\"\n\nThis reverts commit {id}.",
                        c.message.lines().next().unwrap_or("")
                    ),
                    committer: self.identity.committer.clone(),
                    author: self.identity.author.clone(),
                    time_ms: now_ms(),
                    metadata,
                    signature: None,
                })
                .await?;
            let before = state.commit;
            let mut next = state.clone();
            next.commit = new;
            next.seq += 1;
            if self.cas_branch(branch, &next, &version).await?.is_some() {
                // The undo copies the parent's entries: re-check both commits
                // after writing (design 0016).
                if self.is_retired(id).await? || self.is_retired(parent_id).await? {
                    self.undo_branch_move(branch, &next, state).await?;
                    let gone = if self.is_retired(id).await? {
                        id
                    } else {
                        parent_id
                    };
                    return Err(Error::CommitCollected(gone));
                }
                let before = Some(before);
                self.emit(
                    format!("branch:{branch}"),
                    "revert",
                    before,
                    Some(new),
                    changed_paths,
                );
                return Ok(new);
            }
        }
        Err(Error::ConcurrentUpdate(branch.into()))
    }
}
