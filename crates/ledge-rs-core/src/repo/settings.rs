//! Repository settings and lifecycle: branch protection (glob patterns) and
//! the recovery window (both cached for 10 s), and checking,
//! re-reading or destroying the repository itself.

use std::time::Instant;

use futures::{StreamExt, TryStreamExt};

use super::recovery::{DEFAULT_RECOVERY_WINDOW_DAYS, check_window};
use super::{MAX_ATTEMPTS, REPO_KEY, Repository, SETTINGS_TTL, from_json, to_json};
use crate::error::{Error, Result};
use crate::glob::glob_match;
use crate::model::RepoConfig;

/// What `repo.json` holds that can change.
#[derive(Clone, Debug)]
pub(super) struct Settings {
    protected_branches: Vec<String>,
    recovery_window_days: u32,
}

impl Settings {
    fn of(cfg: &RepoConfig) -> Self {
        Self {
            protected_branches: cfg.protected_branches.clone(),
            recovery_window_days: cfg
                .recovery_window_days
                .unwrap_or(DEFAULT_RECOVERY_WINDOW_DAYS),
        }
    }
}

impl Repository {
    fn cached_settings(&self) -> std::sync::MutexGuard<'_, Option<(Instant, Settings)>> {
        self.inner
            .settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The mutable settings in `repo.json`, cached for 10 s.
    async fn settings(&self) -> Result<Settings> {
        if let Some((at, s)) = &*self.cached_settings()
            && at.elapsed() < SETTINGS_TTL
        {
            return Ok(s.clone());
        }
        let (bytes, _) = self
            .inner
            .store
            .get(REPO_KEY)
            .await?
            .ok_or_else(|| Error::NotFound("repository".into()))?;
        let cfg: RepoConfig = from_json(&bytes, REPO_KEY)?;
        self.ensure_same_incarnation(&cfg)?;
        let settings = Settings::of(&cfg);
        *self.cached_settings() = Some((Instant::now(), settings.clone()));
        Ok(settings)
    }

    /// Change `repo.json` with a compare-and-swap.
    async fn update_settings(&self, change: impl Fn(&mut RepoConfig)) -> Result<()> {
        for _ in 0..MAX_ATTEMPTS {
            let (bytes, version) = self
                .inner
                .store
                .get(REPO_KEY)
                .await?
                .ok_or_else(|| Error::NotFound("repository".into()))?;
            let mut cfg: RepoConfig = from_json(&bytes, REPO_KEY)?;
            self.ensure_same_incarnation(&cfg)?;
            change(&mut cfg);
            if self
                .inner
                .store
                .put_if_match(REPO_KEY, to_json(&cfg), &version)
                .await?
                .is_some()
            {
                *self.cached_settings() = Some((Instant::now(), Settings::of(&cfg)));
                return Ok(());
            }
        }
        Err(Error::ConcurrentUpdate("repository settings".into()))
    }

    /// Protected-branch patterns (globs with `*` and `?`). Protected branches
    /// accept only merges: no direct writes, commits, resets or reverts, and
    /// they cannot be deleted. Read from `repo.json`, cached for 10 s.
    pub async fn protected_branches(&self) -> Result<Vec<String>> {
        Ok(self.settings().await?.protected_branches)
    }

    /// Replace the protected-branch patterns (compare-and-swap on `repo.json`).
    pub async fn set_protected_branches(&self, patterns: Vec<String>) -> Result<()> {
        self.change_settings(Some(patterns), None).await
    }

    /// Change several settings in one step: all of them, or none. `None`
    /// leaves a setting as it is.
    pub async fn change_settings(
        &self,
        protected_branches: Option<Vec<String>>,
        recovery_window_days: Option<u32>,
    ) -> Result<()> {
        for p in protected_branches.iter().flatten() {
            if p.is_empty()
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-*?".contains(&b))
            {
                return Err(Error::invalid("branch pattern", p.clone()));
            }
        }
        if let Some(days) = recovery_window_days {
            check_window(days)?;
        }
        self.update_settings(|cfg| {
            if let Some(patterns) = &protected_branches {
                cfg.protected_branches.clone_from(patterns);
            }
            if recovery_window_days.is_some() {
                cfg.recovery_window_days = recovery_window_days;
            }
        })
        .await
    }

    /// Days a deleted branch or tag, or a head left by `reset --hard`, stays
    /// recoverable whatever the age of its data (design 0024). 0: not at all.
    pub async fn recovery_window(&self) -> Result<u32> {
        Ok(self.settings().await?.recovery_window_days)
    }

    /// Change the recovery window, for what is deleted from now on: earlier
    /// deletions keep the window they were promised. At most 3650 days.
    pub async fn set_recovery_window(&self, days: u32) -> Result<()> {
        self.change_settings(None, Some(days)).await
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
        *self.cached_settings() = None;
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
        *self.cached_settings() = None;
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
