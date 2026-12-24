//! Repository settings and lifecycle: branch protection (glob patterns,
//! cached for 10 s, sealed with the repository's settings), and checking,
//! re-reading or destroying the repository itself.

use futures::{StreamExt, TryStreamExt};

use super::{MAX_ATTEMPTS, REPO_KEY, Repository, SETTINGS_TTL, from_json, to_json};
use crate::error::{Error, Result};
use crate::glob::glob_match;
use crate::model::RepoConfig;

impl Repository {
    /// Protected-branch patterns (globs with `*` and `?`). Protected branches
    /// accept only merges: no direct writes, commits, resets or reverts, and
    /// they cannot be deleted. Read from `repo.json`, cached for 10 s.
    pub async fn protected_branches(&self) -> Result<Vec<String>> {
        {
            let guard = self
                .inner
                .protection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((at, p)) = &*guard
                && at.elapsed() < SETTINGS_TTL
            {
                return Ok(p.clone());
            }
        }
        let (bytes, _) = self
            .inner
            .store
            .get(REPO_KEY)
            .await?
            .ok_or_else(|| Error::NotFound("repository".into()))?;
        let cfg: RepoConfig = from_json(&bytes, REPO_KEY)?;
        self.ensure_same_incarnation(&cfg)?;
        *self
            .inner
            .protection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((std::time::Instant::now(), cfg.protected_branches.clone()));
        Ok(cfg.protected_branches)
    }

    /// Replace the protected-branch patterns (compare-and-swap on `repo.json`).
    pub async fn set_protected_branches(&self, patterns: Vec<String>) -> Result<()> {
        for p in &patterns {
            if p.is_empty()
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-*?".contains(&b))
            {
                return Err(Error::invalid("branch pattern", p.clone()));
            }
        }
        for _ in 0..MAX_ATTEMPTS {
            let (bytes, version) = self
                .inner
                .store
                .get(REPO_KEY)
                .await?
                .ok_or_else(|| Error::NotFound("repository".into()))?;
            let mut cfg: RepoConfig = from_json(&bytes, REPO_KEY)?;
            self.ensure_same_incarnation(&cfg)?;
            cfg.protected_branches.clone_from(&patterns);
            if self
                .inner
                .store
                .put_if_match(REPO_KEY, to_json(&cfg), &version)
                .await?
                .is_some()
            {
                *self
                    .inner
                    .protection
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((std::time::Instant::now(), patterns));
                return Ok(());
            }
        }
        Err(Error::ConcurrentUpdate("repository settings".into()))
    }

    /// `true` if `branch` matches a protected pattern.
    pub async fn is_protected(&self, branch: &str) -> Result<bool> {
        Ok(self
            .protected_branches()
            .await?
            .iter()
            .any(|p| glob_match(p, branch)))
    }

    pub(super) async fn ensure_unprotected(&self, branch: &str) -> Result<()> {
        if self.is_protected(branch).await? {
            Err(Error::BranchProtected(branch.into()))
        } else {
            Ok(())
        }
    }

    /// Forget the cached settings, so the next settings read goes to storage,
    /// as it would once the 10 s settings cache expires. For tests that
    /// simulate another replica's view without waiting.
    #[doc(hidden)]
    pub fn forget_cached_settings(&self) {
        *self
            .inner
            .protection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Fail with [`Error::NotFound`] if the repository was deleted, or deleted
    /// and recreated (possibly by another process; noticed within the 10 s
    /// settings cache). A recreated repository is a different one: reopen it.
    pub async fn ensure_exists(&self) -> Result<()> {
        self.protected_branches().await.map(|_| ())
    }

    /// `repo.json` must still describe the repository this handle opened. A
    /// repository deleted and recreated under the same name has the same
    /// `repo.json` key but a different creation time (and possibly default
    /// branch or tree parameters). Serving it from this handle would report the
    /// old settings and, worse, reuse this handle's cache namespace, whose
    /// nodes may no longer exist in storage: tree writes skip cached nodes, so
    /// a commit could point at a missing node (#187).
    fn ensure_same_incarnation(&self, cfg: &RepoConfig) -> Result<()> {
        let mine = &self.inner.config;
        if cfg.created_ms == mine.created_ms
            && cfg.default_branch == mine.default_branch
            && cfg.tree == mine.tree
        {
            Ok(())
        } else {
            Err(Error::NotFound(
                "repository (deleted and recreated since this handle was opened)".into(),
            ))
        }
    }

    /// Delete the repository: its settings first (so it disappears at once),
    /// then every object in its namespace. Returns the number of objects deleted.
    pub async fn destroy(&self) -> Result<usize> {
        self.inner.store.delete(REPO_KEY).await?;
        *self
            .inner
            .protection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let keys = self.inner.store.list("").await?;
        let n = keys.len();
        let store = &self.inner.store;
        futures::stream::iter(
            keys.into_iter()
                .map(|k| async move { store.delete(&k).await }),
        )
        .buffer_unordered(64)
        .try_collect::<Vec<()>>()
        .await?;
        Ok(n)
    }
}
