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

use std::collections::{BTreeMap, BinaryHeap, HashMap};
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
use crate::id::{CommitId, TreeId};
use crate::model::{BranchState, Commit, RepoConfig, StagedRecord, TagState};
use crate::store::{Store, Version};
use crate::tree::{Change, TreeConfig, Trees};

mod fs;
mod fsck;
mod gc;
mod history;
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
        let trees = Trees::with_cache(store.clone(), config.tree, cache.clone());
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
                ns: crate::Cache::namespace(),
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

    // ---- refs ----------------------------------------------------------

    async fn read_branch(&self, name: &str) -> Result<Option<(BranchState, Version)>> {
        let key = branch_key(name);
        match self.inner.store.get(&key).await? {
            Some((b, v)) => Ok(Some((from_json(&b, &key)?, v))),
            None => Ok(None),
        }
    }

    async fn branch(&self, name: &str) -> Result<(BranchState, Version)> {
        self.read_branch(name)
            .await?
            .ok_or_else(|| Error::NotFound(format!("branch {name}")))
    }

    async fn cas_branch(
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

    async fn create_branch_at(&self, name: &str, commit: CommitId) -> Result<()> {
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
    async fn undo_branch_move(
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

    /// Delete a branch. Its uncommitted changes are discarded.
    pub async fn delete_branch(&self, name: &str) -> Result<()> {
        self.ensure_unprotected(name).await?;
        if name == self.inner.config.default_branch {
            return Err(Error::invalid("branch to delete (default branch)", name));
        }
        let (state, _) = self.branch(name).await?;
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

    /// Delete a tag.
    pub async fn delete_tag(&self, name: &str) -> Result<()> {
        validate_name("tag name", name)?;
        let key = tag_key(name);
        let Some((bytes, _)) = self.inner.store.get(&key).await? else {
            return Err(Error::NotFound(format!("tag {name}")));
        };
        let before = from_json::<TagState>(&bytes, &key).ok().map(|t| t.commit);
        self.inner.store.delete(&key).await?;
        self.emit(format!("tag:{name}"), "delete", before, None, None);
        Ok(())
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

    async fn resolve_full(&self, reference: &str) -> Result<Resolved> {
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
    async fn resolve_named(&self, reference: &str) -> Result<(CommitId, bool)> {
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
    async fn ensure_not_retired(&self, id: CommitId) -> Result<()> {
        if self.is_retired(id).await? {
            return Err(Error::CommitCollected(id));
        }
        Ok(())
    }

    /// The error for a data object that is gone: `commit-collected` if the
    /// commit `reference` resolves to was retired, otherwise `not-found`.
    async fn missing_data(&self, reference: &str, path: &str, address: &str) -> Error {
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

    // ---- staging: writes -------------------------------------------------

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
    async fn stage(&self, branch: &str, path: &str, entry: Option<Entry>) -> Result<()> {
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
            let key = staging_key(&token, path);
            if let Some((b, _)) = self.inner.store.get(&key).await? {
                let rec: StagedRecord = from_json(&b, &key)?;
                return Ok(Some(rec.entry));
            }
        }
        Ok(None)
    }

    /// All records under `tokens` (newest first); newer tokens win.
    async fn read_staged(&self, tokens: &[String]) -> Result<BTreeMap<String, Option<Entry>>> {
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
                (c.tree, self.read_staged(&state.tokens()).await?)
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
        let tree = self.commit_info(state.commit).await?.tree;
        let staged = self.read_staged(&state.tokens()).await?;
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

    // ---- diff and merge ----------------------------------------------------

    /// Committed differences between two refs (uncommitted changes are ignored).
    pub async fn diff(&self, left: &str, right: &str) -> Result<Vec<Change>> {
        let (l, r) = futures::try_join!(self.resolve(left), self.resolve(right))?;
        let (lc, rc) = futures::try_join!(self.commit_info(l), self.commit_info(r))?;
        self.inner.trees.diff(lc.tree, rc.tree).await
    }

    /// Best common ancestor of two commits (highest generation; one of them
    /// if there are several, as in criss-cross histories).
    pub async fn merge_base(&self, a: CommitId, b: CommitId) -> Result<Option<CommitId>> {
        const A: u8 = 1;
        const B: u8 = 2;
        if a == b {
            return Ok(Some(a));
        }
        let mut flags: HashMap<CommitId, u8> = HashMap::new();
        let mut heap = BinaryHeap::new();
        for (id, f) in [(a, A), (b, B)] {
            let c = self.commit_info(id).await?;
            *flags.entry(id).or_default() |= f;
            heap.push((c.generation, id));
        }
        while let Some((_, id)) = heap.pop() {
            let f = flags[&id];
            if f == A | B {
                return Ok(Some(id));
            }
            let c = self.commit_info(id).await?;
            for p in c.parents {
                let pf = flags.entry(p).or_default();
                if *pf | f != *pf {
                    *pf |= f;
                    let pc = self.commit_info(p).await?;
                    heap.push((pc.generation, p));
                }
            }
        }
        Ok(None)
    }

    /// Merge `source` (any ref) into branch `dest`, creating a merge commit
    /// whose parents are `[dest head, source]`.
    ///
    /// Three-way merge over the merge base, by whole paths (design note,
    /// "Merge"). Retries automatically if `dest` moves while merging.
    pub async fn merge(&self, source: &str, dest: &str, opts: &MergeOptions) -> Result<CommitId> {
        let (src, named) = self.resolve_named(source).await?;
        if !named {
            self.ensure_not_retired(src).await?;
        }
        for attempt in 0..MERGE_ATTEMPTS {
            if attempt > 0 {
                backoff(attempt).await;
            }
            let (state, version) = self.branch(dest).await?;
            if !self.uncommitted(dest).await?.is_empty() {
                return Err(Error::DestinationDirty(dest.into()));
            }
            let dest_head = state.commit;
            let base = self.merge_base(src, dest_head).await?.ok_or_else(|| {
                Error::NothingToMerge(format!("{source} and {dest} share no history"))
            })?;
            if base == src {
                return Err(Error::NothingToMerge(format!(
                    "{dest} already contains {source}"
                )));
            }
            let (bc, sc, dc) = futures::try_join!(
                self.commit_info(base),
                self.commit_info(src),
                self.commit_info(dest_head)
            )?;
            let changes = self
                .three_way(bc.tree, sc.tree, dc.tree, opts.strategy)
                .await?;
            let changed_paths: Option<Vec<String>> =
                self.observed().then(|| changes.keys().cloned().collect());
            let tree = self.inner.trees.apply(dc.tree, changes).await?;
            let message = if opts.message.is_empty() {
                format!("Merge {source} into {dest}")
            } else {
                opts.message.clone()
            };
            let id = self
                .write_commit(Commit {
                    format: FORMAT,
                    parents: vec![dest_head, src],
                    tree,
                    generation: dc.generation.max(sc.generation) + 1,
                    message,
                    committer: self.identity.committer.clone(),
                    author: self.identity.author.clone(),
                    time_ms: now_ms(),
                    metadata: opts.metadata.clone(),
                    signature: None,
                })
                .await?;
            let mut next = state.clone();
            next.commit = id;
            next.seq += 1;
            if self.cas_branch(dest, &next, &version).await?.is_some() {
                // Re-check after writing: GC may have retired the source
                // meanwhile (design 0016). If so, move `dest` back.
                if self.is_retired(src).await? {
                    self.undo_branch_move(dest, &next, state).await?;
                    return Err(Error::CommitCollected(src));
                }
                let before = Some(dest_head);
                self.emit(
                    format!("branch:{dest}"),
                    "merge",
                    before,
                    Some(id),
                    changed_paths,
                );
                return Ok(id);
            }
            // dest moved: recompute against its new head.
        }
        Err(Error::ConcurrentUpdate(dest.into()))
    }

    /// Changes to apply to the destination tree. Rules (per path, by identity):
    /// unchanged on one side -> take the other; changed the same way -> keep;
    /// changed differently (incl. change vs delete) -> conflict / strategy.
    async fn three_way(
        &self,
        base: TreeId,
        src: TreeId,
        dst: TreeId,
        strategy: MergeStrategy,
    ) -> Result<BTreeMap<String, Option<Entry>>> {
        let trees = &self.inner.trees;
        let (ds, dd) = futures::try_join!(trees.diff(base, src), trees.diff(base, dst))?;
        let dd: HashMap<String, Option<Entry>> =
            dd.into_iter().map(|c| (c.path, c.right)).collect();
        let mut out = BTreeMap::new();
        let mut conflicts = Vec::new();
        for c in ds {
            match dd.get(&c.path) {
                None => {
                    out.insert(c.path, c.right);
                }
                Some(d) => {
                    let same = match (&c.right, d) {
                        (Some(a), Some(b)) => a.same_as(b),
                        (None, None) => true,
                        _ => false,
                    };
                    if same {
                        continue;
                    }
                    match strategy {
                        MergeStrategy::Fail => conflicts.push(c.path),
                        MergeStrategy::SourceWins => {
                            out.insert(c.path, c.right);
                        }
                        MergeStrategy::DestWins => {}
                    }
                }
            }
        }
        if conflicts.is_empty() {
            Ok(out)
        } else {
            Err(Error::Conflict(conflicts))
        }
    }
}
