//! Options of repository operations and handles: merge strategy and
//! options, object attributes, reset scope, and client-side handle options.

use std::collections::BTreeMap;
use std::sync::Arc;

/// How to resolve paths changed differently on both sides of a merge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MergeStrategy {
    /// Fail with [`Error::Conflict`](crate::Error::Conflict).
    #[default]
    Fail,
    /// Take the source version.
    SourceWins,
    /// Keep the destination version.
    DestWins,
}

/// Options for [`Repository::merge`](crate::Repository::merge).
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

/// Which uncommitted changes [`Repository::reset`](crate::Repository::reset) discards.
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
    /// The recovery window of a repository created with these options, in
    /// days (design 0024). `None`: the default, 7. Opening ignores it.
    pub recovery_window_days: Option<u32>,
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
    /// Limits of the merge queue (design 0019).
    pub merge_queue: crate::MergeQueueOptions,
    /// Told what the merge queue does, for metrics (design 0019).
    pub queue_observer: Option<Arc<dyn crate::QueueObserver>>,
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
            recovery_window_days: None,
            signer: None,
            trusted: None,
            cache: None,
            name: String::new(),
            observer: None,
            audit_max_paths: 100,
            merge_queue: crate::MergeQueueOptions::default(),
            queue_observer: None,
            unsafe_skip_write_validation: false,
        }
    }
}
