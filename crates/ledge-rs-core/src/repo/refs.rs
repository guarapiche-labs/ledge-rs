//! Branches, tags and ref resolution: reading and moving branch heads by
//! compare-and-swap, creating and deleting branches and tags, and resolving
//! ref expressions (`main~2`, tags, commit ids and prefixes) to commits,
//! refusing retired commits (design 0016).

use super::recovery::TombstoneKind;
use super::{
    MAX_ATTEMPTS, MIN_PREFIX, Repository, Resolved, branch_key, from_json, new_token,
    parse_ref_expr, retired_key, tag_key, to_json, validate_name,
};
use crate::error::{Error, Result};
use crate::id::CommitId;
use crate::model::{BranchState, TagState};
use crate::store::Version;

impl Repository {
    pub(super) async fn read_branch(&self, name: &str) -> Result<Option<(BranchState, Version)>> {
        let key = branch_key(name);
        match self.inner.store.get(&key).await? {
            Some((b, v)) => Ok(Some((from_json(&b, &key)?, v))),
            None => Ok(None),
        }
    }

    pub(super) async fn branch(&self, name: &str) -> Result<(BranchState, Version)> {
        self.read_branch(name)
            .await?
            .ok_or_else(|| Error::NotFound(format!("branch {name}")))
    }

    pub(super) async fn cas_branch(
        &self,
        name: &str,
        new: &BranchState,
        expected: &Version,
    ) -> Result<Option<Version>> {
        self.inner
            .store
            .put_if_match(&branch_key(name), to_json(new), expected)
            .await
    }

    /// Current state of a branch.
    pub async fn branch_state(&self, name: &str) -> Result<BranchState> {
        Ok(self.branch(name).await?.0)
    }

    pub(super) async fn create_branch_at(&self, name: &str, commit: CommitId) -> Result<()> {
        validate_name("branch name", name)?;
        let state = BranchState {
            commit,
            staging: new_token(),
            sealed: vec![],
            seq: 0,
        };
        if self
            .inner
            .store
            .put_if_absent(&branch_key(name), to_json(&state))
            .await?
        {
            Ok(())
        } else {
            Err(Error::AlreadyExists(format!("branch {name}")))
        }
    }

    /// Create branch `name` pointing at the commit `from` resolves to.
    /// Zero-copy: only a ref is written. Uncommitted changes on `from` are not carried over.
    pub async fn create_branch(&self, name: &str, from: &str) -> Result<CommitId> {
        let (commit, named) = self.resolve_named(from).await?;
        if !named {
            self.ensure_not_retired(commit).await?;
        }
        self.create_branch_at(name, commit).await?;
        // Re-check after writing: GC may have retired the commit meanwhile
        // (design 0016). If so, back out; GC kept the data if it saw our ref.
        if self.is_retired(commit).await? {
            if let Some((s, _)) = self.read_branch(name).await?
                && s.commit == commit
                && s.seq == 0
            {
                self.inner.store.delete(&branch_key(name)).await?;
            }
            return Err(Error::CommitCollected(commit));
        }
        self.emit(format!("branch:{name}"), "create", None, Some(commit), None);
        Ok(commit)
    }

    /// Move `name` back from `moved` to `back`'s commit, if nobody moved it
    /// since (design 0016). Returns whether it was moved back.
    pub(super) async fn undo_branch_move(
        &self,
        name: &str,
        moved: &BranchState,
        back: BranchState,
    ) -> Result<bool> {
        let Some((current, version)) = self.read_branch(name).await? else {
            return Ok(false);
        };
        if current != *moved {
            return Ok(false);
        }
        let mut back = back;
        back.seq = moved.seq + 1;
        Ok(self.cas_branch(name, &back, &version).await?.is_some())
    }

    /// Delete a branch. Its uncommitted changes are discarded. Its last
    /// commit stays recoverable for the recovery window
    /// ([`Repository::deleted_branches`], design 0024).
    pub async fn delete_branch(&self, name: &str) -> Result<()> {
        self.ensure_unprotected(name).await?;
        if name == self.inner.config.default_branch {
            return Err(Error::invalid("branch to delete (default branch)", name));
        }
        // The tombstone is stored before the ref goes (design 0024). If the
        // branch moved while it was written, its new head needs one too.
        let mut state = self.branch(name).await?.0;
        let mut attempts = 0;
        loop {
            self.retain(TombstoneKind::Delete, name, state.commit)
                .await?;
            let now = self.branch(name).await?.0;
            if now.commit == state.commit {
                break;
            }
            state = now;
            attempts += 1;
            if attempts == MAX_ATTEMPTS {
                return Err(Error::ConcurrentUpdate(name.into()));
            }
        }
        self.inner.store.delete(&branch_key(name)).await?;
        self.emit(
            format!("branch:{name}"),
            "delete",
            Some(state.commit),
            None,
            None,
        );
        Ok(())
    }

    /// Branch names.
    pub async fn branches(&self) -> Result<Vec<String>> {
        let prefix = "_ledge/refs/branches/";
        let mut names: Vec<_> = self
            .inner
            .store
            .list(prefix)
            .await?
            .into_iter()
            .filter_map(|k| k.strip_prefix(prefix).map(str::to_owned))
            .collect();
        names.sort();
        Ok(names)
    }

    /// Delete a tag. Its commit stays recoverable for the recovery window
    /// (design 0024).
    pub async fn delete_tag(&self, name: &str) -> Result<()> {
        validate_name("tag name", name)?;
        let key = tag_key(name);
        let Some((bytes, _)) = self.inner.store.get(&key).await? else {
            return Err(Error::NotFound(format!("tag {name}")));
        };
        let before = from_json::<TagState>(&bytes, &key).ok().map(|t| t.commit);
        if let Some(commit) = before {
            // Before the ref goes (design 0024).
            self.retain(TombstoneKind::DeleteTag, name, commit).await?;
        }
        self.inner.store.delete(&key).await?;
        self.emit(format!("tag:{name}"), "delete", before, None, None);
        Ok(())
    }

    /// Tags and the commits they point to, sorted by name.
    pub async fn tags(&self) -> Result<Vec<(String, CommitId)>> {
        let prefix = "_ledge/refs/tags/";
        let mut out = Vec::new();
        for key in self.inner.store.list(prefix).await? {
            let Some(name) = key.strip_prefix(prefix) else {
                continue;
            };
            if let Some((b, _)) = self.inner.store.get(&key).await? {
                let t: TagState = from_json(&b, &key)?;
                out.push((name.to_owned(), t.commit));
            }
        }
        out.sort();
        Ok(out)
    }

    /// Create tag `name` at the commit `reference` resolves to.
    pub async fn create_tag(&self, name: &str, reference: &str) -> Result<CommitId> {
        validate_name("tag name", name)?;
        let (commit, named) = self.resolve_named(reference).await?;
        if !named {
            self.ensure_not_retired(commit).await?;
        }
        let key = tag_key(name);
        if !self
            .inner
            .store
            .put_if_absent(&key, to_json(&TagState { commit }))
            .await?
        {
            return Err(Error::AlreadyExists(format!("tag {name}")));
        }
        // Re-check after writing, as for branches (design 0016).
        if self.is_retired(commit).await? {
            if let Some((b, _)) = self.inner.store.get(&key).await?
                && from_json::<TagState>(&b, &key)?.commit == commit
            {
                self.inner.store.delete(&key).await?;
            }
            return Err(Error::CommitCollected(commit));
        }
        self.emit(format!("tag:{name}"), "create", None, Some(commit), None);
        Ok(commit)
    }

    pub(super) async fn resolve_full(&self, reference: &str) -> Result<Resolved> {
        Ok(self.resolve_named_full(reference).await?.0)
    }

    /// Like [`Self::resolve_full`], plus whether `reference` starts from a
    /// branch or tag name. Such a commit (or an ancestor of it) is reachable,
    /// so GC can't have retired it when it was resolved (design 0016).
    async fn resolve_named_full(&self, reference: &str) -> Result<(Resolved, bool)> {
        let (base, ops) = parse_ref_expr(reference)?;
        let (resolved, named) = self.resolve_base(base).await?;
        if ops.is_empty() {
            return Ok((resolved, named));
        }
        let mut id = match resolved {
            Resolved::Branch(s) => s.commit,
            Resolved::Commit(c) => c,
        };
        for (op, n) in ops {
            let missing = || Error::NotFound(format!("ref {reference}"));
            if op == '~' {
                // n-th first-parent ancestor
                for _ in 0..n {
                    id = *self
                        .commit_info(id)
                        .await?
                        .parents
                        .first()
                        .ok_or_else(missing)?;
                }
            } else if n > 0 {
                // n-th parent (^0 is the commit itself)
                id = *self
                    .commit_info(id)
                    .await?
                    .parents
                    .get(n - 1)
                    .ok_or_else(missing)?;
            }
        }
        Ok((Resolved::Commit(id), named))
    }

    /// The commit `reference` resolves to, and whether it starts from a
    /// branch or tag name (see [`Self::resolve_named_full`]).
    pub(super) async fn resolve_named(&self, reference: &str) -> Result<(CommitId, bool)> {
        let (resolved, named) = self.resolve_named_full(reference).await?;
        let id = match resolved {
            Resolved::Branch(s) => s.commit,
            Resolved::Commit(c) => c,
        };
        Ok((id, named))
    }

    /// Whether GC retired `id`: it deleted some of its data (design 0016).
    pub(crate) async fn is_retired(&self, id: CommitId) -> Result<bool> {
        self.inner.store.exists(&retired_key(&id)).await
    }

    /// Refuse a retired commit as the target of a ref (design 0016).
    pub(super) async fn ensure_not_retired(&self, id: CommitId) -> Result<()> {
        if self.is_retired(id).await? {
            return Err(Error::CommitCollected(id));
        }
        Ok(())
    }

    /// The error for a data object that is gone: `commit-collected` if the
    /// commit `reference` resolves to was retired, otherwise `not-found`.
    pub(super) async fn missing_data(&self, reference: &str, path: &str, address: &str) -> Error {
        if let Ok(id) = self.resolve(reference).await
            && matches!(self.is_retired(id).await, Ok(true))
        {
            return Error::CommitCollected(id);
        }
        Error::NotFound(format!("data for {path} at {address}"))
    }

    /// Branch, then tag, then full commit id, then unique commit-id prefix.
    /// The flag is `true` for a branch or tag name.
    async fn resolve_base(&self, base: &str) -> Result<(Resolved, bool)> {
        if validate_name("ref", base).is_ok() {
            if let Some((s, _)) = self.read_branch(base).await? {
                return Ok((Resolved::Branch(s), true));
            }
            let key = tag_key(base);
            if let Some((b, _)) = self.inner.store.get(&key).await? {
                let t: TagState = from_json(&b, &key)?;
                return Ok((Resolved::Commit(t.commit), true));
            }
        }
        if let Ok(id) = base.parse::<CommitId>() {
            self.commit_info(id).await?;
            return Ok((Resolved::Commit(id), false));
        }
        let prefix = base.to_ascii_lowercase();
        if prefix.len() >= MIN_PREFIX
            && prefix.len() < 64
            && prefix.bytes().all(|b| b.is_ascii_hexdigit())
        {
            let dir = format!("_ledge/commits/{}", &prefix[..2]);
            let matches: Vec<String> = self
                .inner
                .store
                .list(&dir)
                .await?
                .into_iter()
                .filter_map(|k| k.rsplit('/').next().map(str::to_owned))
                .filter(|name| name.starts_with(&prefix))
                .collect();
            match matches.as_slice() {
                [one] => return Ok((Resolved::Commit(one.parse()?), false)),
                [] => {}
                _ => return Err(Error::invalid("ref (ambiguous commit prefix)", base)),
            }
        }
        Err(Error::NotFound(format!("ref {base}")))
    }

    /// Resolve a ref expression to a commit: a branch, tag, commit id or
    /// unique id prefix (at least 4 hex digits), optionally followed by
    /// git-style `~N` (N-th first-parent ancestor) and `^N` (N-th parent).
    pub async fn resolve(&self, reference: &str) -> Result<CommitId> {
        Ok(match self.resolve_full(reference).await? {
            Resolved::Branch(s) => s.commit,
            Resolved::Commit(c) => c,
        })
    }
}
