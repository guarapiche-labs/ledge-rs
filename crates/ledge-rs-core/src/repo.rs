//! The repository: branches, staging, commit, diff and merge.
//!
//! Everything lives in object storage under one namespace:
//!
//! ```text
//! _ledge/repo.json                   settings (written last on creation)
//! _ledge/refs/branches/<name>        BranchState, replaced only by compare-and-swap
//! _ledge/refs/tags/<name>            TagState, create-only
//! _ledge/commits/<id>                Commit JSON, id = BLAKE3(bytes), immutable
//! _ledge/nodes/<id>                  tree nodes, id = BLAKE3(bytes), immutable
//! _ledge/staging/<token>/<hash>      one StagedRecord per path per token
//! data/<xx>/<ulid>                   object bytes, written once
//! ```
//!
//! See `docs/design/0001-core-data-model.md` for the protocols and their proofs.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use object_store::ObjectStore;

use crate::error::{Error, Result};
use crate::id::CommitId;
use crate::model::{BranchState, Commit, RepoConfig};
use crate::store::Store;
use crate::tree::{TreeConfig, Trees};

mod commit;
mod fs;
mod fsck;
mod gc;
mod history;
mod keys;
mod merge;
mod options;
mod pages;
mod publish;
mod queue;
mod refs;
pub(crate) mod relation;
mod reset;
mod settings;
mod staging;
mod turns;
mod verify;
pub use fs::{CopyOptions, Listing};
pub use fsck::{DataCheck, FsckOptions, FsckProblem, FsckReport, ProblemKind};
pub use gc::{GcOptions, GcReport};
pub use history::HistoryPage;
use keys::{
    MIN_PREFIX, branch_key, commit_key, from_json, new_token, parse_ref_expr, staging_key,
    staging_prefix, tag_key, to_json, validate_entry, validate_name, validate_path,
};
pub(crate) use keys::{RETIRED_PREFIX, retired_key};
pub use options::{
    ExpectedHead, MergeOptions, MergeStrategy, ObjectOptions, RepoOptions, ResetScope,
};
pub use pages::Page;
pub use queue::{MergeQueueOptions, QueueObserver, QueueRejection};
pub use relation::AheadBehind;
pub use verify::{SignatureProblem, SignatureReport};

const FORMAT: u32 = 1;
const REPO_KEY: &str = "_ledge/repo.json";
const STAGING_CONCURRENCY: usize = 64;
const MAX_ATTEMPTS: usize = 16;
/// Merges into a busy branch retry more, with jittered exponential backoff.
const MERGE_ATTEMPTS: usize = 64;

/// Sleep for a random duration in `[0, min(2^attempt * 5ms, 500ms)]` (full jitter).
async fn backoff(attempt: usize) {
    let cap_ms = (5u64 << attempt.min(10)).min(500);
    let r = u64::try_from(ulid::Ulid::generate().random() & u128::from(u64::MAX)).unwrap_or(0);
    tokio::time::sleep(std::time::Duration::from_millis(r % (cap_ms + 1))).await;
}

/// What a ref resolved to.
#[derive(Clone, Debug)]
enum Resolved {
    Branch(BranchState),
    Commit(CommitId),
}

/// A ledge repository in one storage namespace.
#[derive(Debug, Clone)]
pub struct Repository {
    inner: Arc<Inner>,
    identity: Arc<Identity>,
}

/// Who is acting: recorded on every commit this handle creates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    committer: String,
    author: Option<String>,
    /// The request this handle serves, for audit events (design 0012).
    context: Option<crate::AuditContext>,
}

#[derive(Debug)]
struct Inner {
    store: Store,
    trees: Trees,
    config: RepoConfig,
    opts: RepoOptions,
    /// Nodes and commits are immutable, so caching never needs invalidation.
    cache: crate::Cache,
    /// This repository's namespace in `cache`.
    ns: u64,
    /// Protected-branch patterns, refreshed from `repo.json` at most every
    /// `SETTINGS_TTL` so changes made elsewhere take effect quickly.
    protection: std::sync::Mutex<Option<(std::time::Instant, Vec<String>)>>,
    /// Merges waiting to be published, per branch (design 0019).
    queues: queue::Queues,
    /// Turns between processes that merge into the same branch (design 0025).
    turns: turns::Turns,
}

const SETTINGS_TTL: std::time::Duration = std::time::Duration::from_secs(10);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Creation time of a new repository: the wall clock, but strictly increasing
/// within the process. A repository deleted and recreated here, even within
/// one millisecond, is then always a different incarnation (#187). Across
/// processes this relies on clocks: an equal `created_ms` would need the
/// recreation's clock to land on the original creation's millisecond, which
/// takes a skew equal to the time between them (deleting and recreating takes
/// several storage round trips).
fn creation_ms() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = now_ms();
    let mut last = LAST.load(Relaxed);
    loop {
        let next = now.max(last + 1);
        match LAST.compare_exchange_weak(last, next, Relaxed, Relaxed) {
            Ok(_) => return next,
            Err(seen) => last = seen,
        }
    }
}

impl Repository {
    /// Create a repository in `store` under the namespace `root`.
    pub async fn create(
        store: Arc<dyn ObjectStore>,
        root: &str,
        default_branch: &str,
        tree: TreeConfig,
        opts: RepoOptions,
    ) -> Result<Self> {
        Self::create_on(Store::new(store, root), default_branch, tree, opts).await
    }

    /// Like [`Repository::create`], on an already-configured [`Store`].
    pub async fn create_on(
        store: Store,
        default_branch: &str,
        tree: TreeConfig,
        opts: RepoOptions,
    ) -> Result<Self> {
        validate_name("branch name", default_branch)?;
        opts.merge_queue.validate()?;
        if store.get(REPO_KEY).await?.is_some() {
            return Err(Error::AlreadyExists("repository".into()));
        }
        let config = RepoConfig {
            format: FORMAT,
            default_branch: default_branch.into(),
            tree,
            created_ms: creation_ms(),
            protected_branches: vec![default_branch.to_owned()],
        };
        let repo = Self::from_parts(store, config, opts);
        // Initial commit and branch first, settings last: the repository only
        // becomes visible once everything it points to exists.
        let empty = repo.inner.trees.empty().await?;
        let commit = repo
            .write_commit(Commit {
                format: FORMAT,
                parents: vec![],
                tree: empty,
                generation: 1,
                message: "Repository created".into(),
                committer: repo.identity.committer.clone(),
                author: None,
                time_ms: now_ms(),
                metadata: BTreeMap::new(),
                signature: None,
            })
            .await?;
        repo.create_branch_at(default_branch, commit).await?;
        if !repo
            .inner
            .store
            .put_if_absent(REPO_KEY, to_json(&repo.inner.config))
            .await?
        {
            return Err(Error::AlreadyExists("repository".into()));
        }
        Ok(repo)
    }

    /// Open an existing repository.
    pub async fn open(store: Arc<dyn ObjectStore>, root: &str, opts: RepoOptions) -> Result<Self> {
        Self::open_on(Store::new(store, root), opts).await
    }

    /// Like [`Repository::open`], on an already-configured [`Store`].
    pub async fn open_on(store: Store, opts: RepoOptions) -> Result<Self> {
        opts.merge_queue.validate()?;
        let (bytes, _) = store
            .get(REPO_KEY)
            .await?
            .ok_or_else(|| Error::NotFound("repository".into()))?;
        let config: RepoConfig = from_json(&bytes, REPO_KEY)?;
        if config.format != FORMAT {
            return Err(Error::corrupt(
                REPO_KEY,
                format!("unsupported format {}", config.format),
            ));
        }
        Ok(Self::from_parts(store, config, opts))
    }

    fn from_parts(store: Store, config: RepoConfig, opts: RepoOptions) -> Self {
        let cache = opts.cache.clone().unwrap_or_else(crate::Cache::global);
        // One namespace for this handle's nodes and commits: the cache keys
        // already tell the two kinds apart (#193).
        let ns = crate::Cache::namespace();
        let trees = Trees::with_namespace(store.clone(), config.tree, cache.clone(), ns);
        let identity = Arc::new(Identity {
            committer: opts.committer.clone(),
            author: None,
            context: None,
        });
        Self {
            inner: Arc::new(Inner {
                store,
                trees,
                config,
                opts,
                cache,
                ns,
                protection: std::sync::Mutex::default(),
                queues: queue::Queues::default(),
                turns: turns::Turns::default(),
            }),
            identity,
        }
    }

    /// A handle to the same repository that records `committer` (and
    /// optionally a different `author`) on the commits it creates. Cheap:
    /// shares stores and caches. The service uses one per request, with the
    /// authenticated principal as committer.
    #[must_use]
    pub fn with_identity(&self, committer: impl Into<String>, author: Option<String>) -> Self {
        let committer = committer.into();
        let author = author.filter(|a| a != &committer);
        Self {
            inner: self.inner.clone(),
            identity: Arc::new(Identity {
                committer,
                author,
                context: self.identity.context.clone(),
            }),
        }
    }

    /// A handle to the same repository whose ref changes are reported with
    /// `context` (the request they belong to; design 0012). Explicit, so it
    /// survives spawned tasks and retries.
    #[must_use]
    pub fn with_context(&self, context: crate::AuditContext) -> Self {
        Self {
            inner: self.inner.clone(),
            identity: Arc::new(Identity {
                committer: self.identity.committer.clone(),
                author: self.identity.author.clone(),
                context: Some(context),
            }),
        }
    }

    /// Whether ref changes are reported (callers skip collecting paths otherwise).
    fn observed(&self) -> bool {
        self.inner.opts.observer.is_some()
    }

    /// Report a ref change to the observer, if any.
    fn emit(
        &self,
        reference: String,
        op: &'static str,
        before: Option<CommitId>,
        after: Option<CommitId>,
        paths: Option<Vec<String>>,
    ) {
        self.emit_checked(reference, op, before, after, paths, None);
    }

    /// [`emit`](Self::emit), recording the expected head a batch commit
    /// was checked against (design 0017).
    fn emit_checked(
        &self,
        reference: String,
        op: &'static str,
        before: Option<CommitId>,
        after: Option<CommitId>,
        paths: Option<Vec<String>>,
        expected: Option<ExpectedHead>,
    ) {
        let Some(observer) = &self.inner.opts.observer else {
            return;
        };
        let (paths, changed, paths_truncated) = match paths {
            Some(p) if p.len() > self.inner.opts.audit_max_paths => (None, Some(p.len()), true),
            Some(mut p) => {
                p.sort();
                let n = p.len();
                (Some(p), Some(n), false)
            }
            None => (None, None, false),
        };
        observer.ref_moved(&crate::RefEvent {
            repo: self.inner.opts.name.clone(),
            reference,
            op,
            before,
            after,
            committer: self.identity.committer.clone(),
            author: self.identity.author.clone(),
            context: self.identity.context.clone(),
            paths,
            changed,
            paths_truncated,
            expected_head: expected.and_then(|e| e.commit()),
            check: expected.map(|e| e.check()),
        });
    }

    /// Committer recorded by this handle.
    #[must_use]
    pub fn committer(&self) -> &str {
        &self.identity.committer
    }

    // ---- accessors -------------------------------------------------------

    /// Repository settings.
    #[must_use]
    pub fn config(&self) -> &RepoConfig {
        &self.inner.config
    }

    /// The underlying store (request counters live here).
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.inner.store
    }

    /// Tree access (for experiments and tooling).
    #[must_use]
    pub fn trees(&self) -> &Trees {
        &self.inner.trees
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #193: a handle keeps its nodes and commits in one cache namespace
    /// (the keys tell the two kinds apart); another handle gets its own.
    #[tokio::test]
    async fn nodes_and_commits_share_one_namespace() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let repo = Repository::create(
            store.clone(),
            "lake",
            "main",
            TreeConfig::default(),
            RepoOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(repo.inner.trees.namespace(), repo.inner.ns);
        let other = Repository::open(store, "lake", RepoOptions::default())
            .await
            .unwrap();
        assert_eq!(other.inner.trees.namespace(), other.inner.ns);
        assert_ne!(other.inner.ns, repo.inner.ns);
    }
}
