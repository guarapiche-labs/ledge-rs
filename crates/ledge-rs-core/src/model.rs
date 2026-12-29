//! Commits, branch states and repository settings, stored as JSON.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::id::{CommitId, TreeId};
use crate::tree::TreeConfig;

/// An immutable snapshot of the repository, stored at `_ledge/commits/<id>`
/// where `id` is the BLAKE3 hash of the stored JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    /// Encoding version.
    pub format: u32,
    /// Parent commits. Root commits have none; merges have two (destination first).
    pub parents: Vec<CommitId>,
    /// Root of the committed tree.
    pub tree: TreeId,
    /// 1 + the largest parent generation (1 for root commits). Speeds up merge-base search.
    pub generation: u64,
    /// Commit message.
    pub message: String,
    /// Who committed: the identity that performed the operation.
    pub committer: String,
    /// Who authored the change, if different from the committer (git semantics:
    /// a claim by the committer, e.g. the user a CI identity acts for).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Commit time, Unix milliseconds.
    pub time_ms: i64,
    /// User metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// The server's signature over all other fields (ADR 0009). Unsigned
    /// commits omit it, so their bytes (and ids) are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<crate::signing::CommitSignature>,
}

/// The mutable state of a branch, stored at `_ledge/refs/branches/<name>`
/// and only ever replaced by compare-and-swap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchState {
    /// Head commit.
    pub commit: CommitId,
    /// Staging token that new writes go to.
    pub staging: String,
    /// Older tokens whose writes are not yet committed, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sealed: Vec<String>,
    /// Incremented on every update, so no two states are byte-identical (no ABA).
    pub seq: u64,
}

impl BranchState {
    /// Tokens to consult for uncommitted data, newest first.
    #[must_use]
    pub fn tokens(&self) -> Vec<String> {
        std::iter::once(self.staging.clone())
            .chain(self.sealed.iter().cloned())
            .collect()
    }
}

/// A tag, stored at `_ledge/refs/tags/<name>` (create-only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagState {
    /// Tagged commit.
    pub commit: CommitId,
}

/// Repository settings, stored at `_ledge/repo.json`; written last on creation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoConfig {
    /// Storage format version.
    pub format: u32,
    /// Default branch name.
    pub default_branch: String,
    /// Tree chunking parameters (fixed for the repository's lifetime).
    pub tree: TreeConfig,
    /// Creation time, Unix milliseconds.
    pub created_ms: i64,
    /// Protected-branch patterns: these branches accept only merges.
    /// Defaults to the default branch at creation. Mutable (CAS on `repo.json`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_branches: Vec<String>,
    /// Days a deleted branch or tag, or a head left by `reset --hard`, stays
    /// recoverable (design 0024). `None`: the default, 7. 0: not at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_window_days: Option<u32>,
}

/// A staged (uncommitted) change, stored at `_ledge/staging/<token>/<hash(path)>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StagedRecord {
    pub path: String,
    /// `None` is a deletion (tombstone).
    pub entry: Option<crate::entry::Entry>,
}
