//! Repositories under one storage root: `<root>/repos/<name>/`.
//!
//! The layout *is* the catalog: listing repositories lists that prefix, so
//! there is no index to keep consistent across replicas or processes.
//! `ledge-server` serves a catalog; embedded users (Python `ledgers.Catalog`,
//! `ledge ui`) can open the same directory or bucket directly.

use std::collections::HashMap;
use std::sync::Arc;

use crate::{Error, RepoOptions, Repository, Store, TreeConfig};
use object_store::ObjectStore;
use tokio::sync::RwLock;

/// Repository names: DNS-label-like, safe in URLs and key prefixes.
pub fn validate_repo_name(name: &str) -> Result<(), Error> {
    let ok = (3..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid {
            what: "repository name ([a-z0-9-], 3-63 chars)".into(),
            value: name.to_owned(),
        })
    }
}

/// The set of repositories served by this process. Handles are cached;
/// deletions and recreations by other replicas are noticed within the core's
/// 10 s settings cache.
#[derive(Debug)]
pub struct Catalog {
    store: Arc<dyn ObjectStore>,
    root: String,
    committer: String,
    signer: Option<Arc<crate::SigningKey>>,
    trusted: Option<Arc<crate::TrustedKeys>>,
    /// Node and commit cache shared by every repository of the catalog.
    nodes: crate::Cache,
    /// Told about every branch and tag change in every repository (design 0012).
    observer: Option<Arc<dyn crate::RefObserver>>,
    audit_max_paths: usize,
    /// The merge queue's limits and observer for every repository (design 0019).
    merge_queue: crate::MergeQueueOptions,
    recovery_window_days: Option<u32>,
    queue_observer: Option<Arc<dyn crate::QueueObserver>>,
    cache: RwLock<HashMap<String, Repository>>,
}

impl Catalog {
    /// Serve repositories under `root` in `store`.
    #[must_use]
    pub fn new(store: Arc<dyn ObjectStore>, root: impl Into<String>) -> Self {
        Self {
            store,
            root: root.into().trim_matches('/').to_owned(),
            committer: "ledge".into(),
            signer: None,
            trusted: None,
            nodes: crate::Cache::global(),
            observer: None,
            audit_max_paths: 100,
            merge_queue: crate::MergeQueueOptions::default(),
            recovery_window_days: None,
            queue_observer: None,
            cache: RwLock::default(),
        }
    }

    /// Cache tree nodes and commits of all repositories in `cache`, one
    /// byte budget for the whole catalog (#148). The default is the
    /// process-wide [`Cache::global`](crate::Cache::global).
    #[must_use]
    pub fn with_cache(mut self, cache: crate::Cache) -> Self {
        self.nodes = cache;
        self
    }

    /// The node and commit cache in use.
    #[must_use]
    pub fn cache(&self) -> &crate::Cache {
        &self.nodes
    }

    /// A [`Store`] scoped to this catalog's storage root (`<root>`).
    #[must_use]
    pub fn root_store(&self) -> Store {
        Store::new(self.store.clone(), &self.root)
    }

    /// Default committer of the repository handles (callers usually override
    /// it per request with [`Repository::with_identity`]).
    #[must_use]
    pub fn with_committer(mut self, committer: impl Into<String>) -> Self {
        self.committer = committer.into();
        self
    }

    /// Sign every commit in every repository with `key`, and trust
    /// signatures by `trusted` (plus `key`'s own) when verifying (ADR 0009).
    #[must_use]
    pub fn with_signing(
        mut self,
        key: Option<Arc<crate::SigningKey>>,
        trusted: Option<Arc<crate::TrustedKeys>>,
    ) -> Self {
        self.signer = key;
        self.trusted = trusted;
        self
    }

    /// Report every branch and tag change of every repository to `observer`
    /// (design 0012), listing up to `max_paths` changed paths per event.
    #[must_use]
    pub fn with_observer(
        mut self,
        observer: Arc<dyn crate::RefObserver>,
        max_paths: usize,
    ) -> Self {
        self.observer = Some(observer);
        self.audit_max_paths = max_paths;
        self
    }

    /// The recovery window, in days, of repositories created from now on
    /// (design 0024). Without it, they use the default, 7.
    #[must_use]
    pub fn with_recovery_window(mut self, days: u32) -> Self {
        self.recovery_window_days = Some(days);
        self
    }

    /// Merge-queue limits for every repository, and an observer for its
    /// metrics (design 0019). Limits that [`MergeQueueOptions::validate`]
    /// refuses make opening or creating a repository fail.
    ///
    /// [`MergeQueueOptions::validate`]: crate::MergeQueueOptions::validate
    #[must_use]
    pub fn with_merge_queue(
        mut self,
        limits: crate::MergeQueueOptions,
        observer: Option<Arc<dyn crate::QueueObserver>>,
    ) -> Self {
        self.merge_queue = limits;
        self.queue_observer = observer;
        self
    }

    /// The signing key's id, if commits are signed.
    #[must_use]
    pub fn signing_key_id(&self) -> Option<&str> {
        self.signer.as_deref().map(crate::SigningKey::id)
    }

    /// The trusted public keys: the configured ones plus the signing key's.
    #[must_use]
    pub fn trusted_keys(&self) -> crate::TrustedKeys {
        let mut keys = self.trusted.as_deref().cloned().unwrap_or_default();
        if let Some(k) = &self.signer {
            keys.insert(k.public());
        }
        keys
    }

    fn repo_root(&self, name: &str) -> String {
        if self.root.is_empty() {
            format!("repos/{name}")
        } else {
            format!("{}/repos/{name}", self.root)
        }
    }

    fn opts(&self, name: &str) -> RepoOptions {
        RepoOptions {
            name: name.to_owned(),
            observer: self.observer.clone(),
            audit_max_paths: self.audit_max_paths,
            committer: self.committer.clone(),
            signer: self.signer.clone(),
            trusted: self.trusted.clone(),
            cache: Some(self.nodes.clone()),
            merge_queue: self.merge_queue.clone(),
            recovery_window_days: self.recovery_window_days,
            queue_observer: self.queue_observer.clone(),
            ..RepoOptions::default()
        }
    }

    /// Check the storage root is reachable (readiness probe).
    pub async fn ping(&self) -> Result<(), Error> {
        Store::new(self.store.clone(), self.root.clone())
            .list_dirs("repos")
            .await
            .map(|_| ())
    }

    /// Create a repository.
    pub async fn create(&self, name: &str, default_branch: &str) -> Result<Repository, Error> {
        validate_repo_name(name)?;
        let r = Repository::create(
            self.store.clone(),
            &self.repo_root(name),
            default_branch,
            TreeConfig::default(),
            self.opts(name),
        )
        .await?;
        self.cache.write().await.insert(name.to_owned(), r.clone());
        Ok(r)
    }

    /// Open a repository (cached).
    ///
    /// A cached handle is dropped once its repository is gone: deleted, or
    /// deleted and recreated (a different incarnation), possibly by another
    /// replica. The repository is then opened afresh, with its own cache
    /// namespace (#187).
    pub async fn get(&self, name: &str) -> Result<Repository, Error> {
        validate_repo_name(name)?;
        // Bind the clone first: the read guard must be released before the
        // write lock below is taken, or the catalog deadlocks (#187).
        let cached = self.cache.read().await.get(name).cloned();
        if let Some(r) = cached {
            match r.ensure_exists().await {
                Ok(()) => return Ok(r),
                Err(Error::NotFound(_)) => {
                    self.cache.write().await.remove(name);
                }
                Err(e) => return Err(e),
            }
        }
        let r = match Repository::open(self.store.clone(), &self.repo_root(name), self.opts(name))
            .await
        {
            Err(Error::NotFound(_)) => return Err(Error::NotFound(format!("repository {name}"))),
            other => other?,
        };
        self.cache.write().await.insert(name.to_owned(), r.clone());
        Ok(r)
    }

    /// Names of existing repositories, sorted.
    pub async fn list(&self) -> Result<Vec<String>, Error> {
        let dirs = Store::new(self.store.clone(), self.root.clone())
            .list_dirs("repos")
            .await?;
        let mut out = Vec::new();
        for name in dirs {
            if validate_repo_name(&name).is_ok() && self.get(&name).await.is_ok() {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    /// Delete a repository and all its objects.
    pub async fn delete(&self, name: &str) -> Result<usize, Error> {
        let r = self.get(name).await?;
        let n = r.destroy().await?;
        self.cache.write().await.remove(name);
        Ok(n)
    }
}
