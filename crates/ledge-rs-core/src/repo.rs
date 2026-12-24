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

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use object_store::ObjectStore;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::glob::glob_match;
use crate::id::CommitId;
use crate::model::{BranchState, Commit, RepoConfig};
use crate::store::Store;
use crate::tree::{TreeConfig, Trees};

mod fs;
mod fsck;
mod gc;
mod history;
mod merge;
mod refs;
mod staging;
mod verify;
pub use fs::{CopyOptions, Listing};
pub use fsck::{DataCheck, FsckOptions, FsckProblem, FsckReport, ProblemKind};
pub use gc::{GcOptions, GcReport};
pub use history::HistoryPage;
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

/// How to resolve paths changed differently on both sides of a merge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MergeStrategy {
    /// Fail with [`Error::Conflict`].
    #[default]
    Fail,
    /// Take the source version.
    SourceWins,
    /// Keep the destination version.
    DestWins,
}

/// Options for [`Repository::merge`].
#[derive(Clone, Debug, Default)]
pub struct MergeOptions {
    /// Conflict resolution.
    pub strategy: MergeStrategy,
    /// Commit message (a default is generated if empty).
    pub message: String,
    /// Commit metadata.
    pub metadata: BTreeMap<String, String>,
}

/// Optional attributes of a written object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectOptions {
    /// MIME type.
    pub content_type: Option<String>,
    /// User metadata (part of the entry's identity, so changing it is a change).
    pub metadata: BTreeMap<String, String>,
}

/// Which uncommitted changes [`Repository::reset`] discards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResetScope {
    /// All uncommitted changes on the branch.
    All,
    /// Uncommitted changes to paths starting with this prefix.
    Prefix(String),
    /// The uncommitted change to exactly this path.
    Path(String),
}

/// Client-side options (not stored in the repository).
#[derive(Clone, Debug)]
pub struct RepoOptions {
    /// Name recorded as committer.
    pub committer: String,
    /// Sign every commit this handle creates (ADR 0009).
    pub signer: Option<Arc<crate::signing::SigningKey>>,
    /// Public keys whose commit signatures are trusted, besides the
    /// signer's own (ADR 0009). Configured outside storage.
    pub trusted: Option<Arc<crate::signing::TrustedKeys>>,
    /// Cache for tree nodes and commits; `None` uses the process-wide
    /// [`Cache::global`](crate::Cache::global). Share one across
    /// repositories to bound their total memory (#148).
    pub cache: Option<crate::Cache>,
    /// Repository name, recorded in audit events.
    pub name: String,
    /// Told about every successful branch and tag change (design 0012).
    pub observer: Option<Arc<dyn crate::RefObserver>>,
    /// Audit events list the changed paths up to this many; above it, only the count.
    pub audit_max_paths: usize,
    /// Disable the write-validation step of the staging protocol.
    ///
    /// **Unsafe.** Exists only so experiments can show the write loss that
    /// validation prevents. Never enable it outside tests.
    #[doc(hidden)]
    pub unsafe_skip_write_validation: bool,
}

impl Default for RepoOptions {
    fn default() -> Self {
        Self {
            committer: "ledge".into(),
            signer: None,
            trusted: None,
            cache: None,
            name: String::new(),
            observer: None,
            audit_max_paths: 100,
            unsafe_skip_write_validation: false,
        }
    }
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

fn new_token() -> String {
    ulid::Ulid::generate().to_string().to_lowercase()
}

fn to_json<T: Serialize>(v: &T) -> Bytes {
    Bytes::from(serde_json::to_vec(v).expect("serializable"))
}

fn from_json<T: DeserializeOwned>(b: &[u8], key: &str) -> Result<T> {
    serde_json::from_slice(b).map_err(|e| Error::corrupt(key, e))
}

fn branch_key(name: &str) -> String {
    format!("_ledge/refs/branches/{name}")
}

fn tag_key(name: &str) -> String {
    format!("_ledge/refs/tags/{name}")
}

fn commit_key(id: &CommitId) -> String {
    // Sharded by the first byte so a prefix lookup lists one small directory.
    let hex = id.to_string();
    format!("_ledge/commits/{}/{hex}", &hex[..2])
}

/// Prefix of the markers of retired commits (design 0016).
pub(crate) const RETIRED_PREFIX: &str = "_ledge/gc/retired";

/// Marker of a retired commit: GC deleted (some of) its data (design 0016).
pub(crate) fn retired_key(id: &CommitId) -> String {
    let hex = id.to_string();
    format!("{RETIRED_PREFIX}/{}/{hex}", &hex[..2])
}

/// Minimum length of an abbreviated commit id (as in git).
const MIN_PREFIX: usize = 4;

/// Split `main~2^2` into `("main", [Tilde(2), Caret(2)])`.
fn parse_ref_expr(reference: &str) -> Result<(&str, Vec<(char, usize)>)> {
    let bad = || Error::invalid("ref expression", reference);
    let split = reference.find(['~', '^']).unwrap_or(reference.len());
    let (base, mut rest) = reference.split_at(split);
    if base.is_empty() {
        return Err(bad());
    }
    let mut ops = Vec::new();
    while let Some(op) = rest.chars().next() {
        rest = &rest[1..];
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let n = if digits == 0 {
            1
        } else {
            rest[..digits].parse().map_err(|_| bad())?
        };
        rest = &rest[digits..];
        ops.push((op, n));
    }
    Ok((base, ops))
}

fn staging_prefix(token: &str) -> String {
    format!("_ledge/staging/{token}/")
}

fn staging_key(token: &str, path: &str) -> String {
    // Hashing keeps keys short (S3 caps keys at 1024 bytes) and spreads load.
    let h = blake3::hash(path.as_bytes()).to_hex();
    format!("{}{}", staging_prefix(token), &h[..40])
}

fn validate_name(what: &'static str, name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !name.starts_with(['.', '-']);
    if ok {
        Ok(())
    } else {
        Err(Error::invalid(what, name))
    }
}

/// Entries supplied by callers (`commit_changes`, `put_entry`) may only point
/// at data objects in this repository's `data/` area, never at metadata.
fn validate_entry(entry: &Entry) -> Result<()> {
    let a = &entry.address;
    let ok = a.strip_prefix("data/").is_some_and(|rest| {
        let mut parts = rest.split('/');
        matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some(shard), Some(id), None)
                if shard.len() == 2
                    && !id.is_empty()
                    && shard.bytes().chain(id.bytes()).all(|b| b.is_ascii_alphanumeric())
        )
    });
    if ok {
        Ok(())
    } else {
        Err(Error::invalid(
            "entry address (must be data/<xx>/<id>)",
            a.clone(),
        ))
    }
}

fn validate_path(path: &str) -> Result<()> {
    if path.is_empty() || path.len() > 4096 || path.starts_with('/') || path.contains('\0') {
        return Err(Error::invalid("path", path));
    }
    Ok(())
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
        });
    }

    /// Committer recorded by this handle.
    #[must_use]
    pub fn committer(&self) -> &str {
        &self.identity.committer
    }

    // ---- settings: branch protection -------------------------------------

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

    async fn ensure_unprotected(&self, branch: &str) -> Result<()> {
        if self.is_protected(branch).await? {
            Err(Error::BranchProtected(branch.into()))
        } else {
            Ok(())
        }
    }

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

    // ---- commits -------------------------------------------------------

    async fn write_commit(&self, mut c: Commit) -> Result<CommitId> {
        if c.author.as_deref() == Some(c.committer.as_str()) {
            c.author = None;
        }
        if let Some(key) = &self.inner.opts.signer {
            c.signature = Some(key.sign(&c));
        }
        let bytes = to_json(&c);
        let id = CommitId::of(&bytes);
        self.inner
            .store
            .put_if_absent(&commit_key(&id), bytes)
            .await?;
        Ok(id)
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

    // ---- lifecycle -----------------------------------------------------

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

    // ---- batch commits ---------------------------------------------------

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

    // ---- reset and revert ------------------------------------------------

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
                for token in s.tokens() {
                    self.inner.store.delete(&staging_key(&token, &path)).await?;
                }
                Ok(())
            }
            ResetScope::Prefix(prefix) => {
                let (s, _) = self.branch(branch).await?;
                for token in s.tokens() {
                    let staged = self.read_staged(std::slice::from_ref(&token)).await?;
                    for path in staged.keys().filter(|p| p.starts_with(&prefix)) {
                        self.inner.store.delete(&staging_key(&token, path)).await?;
                    }
                }
                Ok(())
            }
        }
    }

    /// Point `branch` at the commit `to` resolves to and discard its
    /// uncommitted changes (git `reset --hard`). Returns that commit.
    pub async fn reset_hard(&self, branch: &str, to: &str) -> Result<CommitId> {
        self.ensure_unprotected(branch).await?;
        let (target, named) = self.resolve_named(to).await?;
        if !named {
            self.ensure_not_retired(target).await?;
        }
        for _ in 0..MAX_ATTEMPTS {
            let (s, v) = self.branch(branch).await?;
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
