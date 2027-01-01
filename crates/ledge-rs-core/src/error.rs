//! Error type for ledge-rs-core.

use std::borrow::Cow;

use thiserror::Error;

/// Result alias used throughout the crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything that can go wrong in a repository operation.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// The underlying object store failed.
    #[error("object store: {0}")]
    Store(#[from] object_store::Error),

    /// Reading a client-supplied byte stream failed.
    #[error("reading upload stream: {0}")]
    Io(#[from] std::io::Error),

    /// Stored metadata could not be decoded.
    #[error("corrupt metadata at {key}: {reason}")]
    Corrupt {
        /// Object key that failed to decode.
        key: String,
        /// What was wrong with it.
        reason: String,
    },

    /// A repository, branch, ref, commit or path does not exist.
    #[error("not found: {0}")]
    NotFound(String),

    /// The repository or branch to create already exists.
    #[error("already exists: {0}")]
    AlreadyExists(String),

    /// An argument (name, path, ref) is malformed.
    #[error("invalid {what}: {value:?}")]
    Invalid {
        /// Kind of argument.
        what: Cow<'static, str>,
        /// The rejected value.
        value: String,
    },

    /// The branch moved while the operation ran. Nothing was lost; retry.
    #[error("branch {0} was updated concurrently; retry")]
    ConcurrentUpdate(String),

    /// A commit was requested but the branch has no uncommitted changes.
    #[error("no changes to commit on branch {0}")]
    NoChanges(String),

    /// The source has nothing that is not already in the destination.
    #[error("nothing to merge: {0}")]
    NothingToMerge(String),

    /// Merging into a branch with uncommitted changes is refused.
    #[error("destination branch {0} has uncommitted changes")]
    DestinationDirty(String),

    /// The branch is protected: it accepts only merges.
    #[error("branch {0} is protected: it accepts only merges")]
    BranchProtected(String),

    /// The service rejected the credentials (remote backends).
    #[error("unauthenticated: {0}")]
    Unauthenticated(String),

    /// The caller is not allowed to do this (remote backends).
    #[error("forbidden: {0}")]
    Forbidden(String),

    /// A byte range starts at or past the end of the object.
    #[error("range not satisfiable: the object is {size} bytes")]
    RangeNotSatisfiable {
        /// The object's size.
        size: u64,
    },

    /// Any other failure of a remote ledge service (transport or HTTP error).
    #[error("ledge service error ({status}): {detail}")]
    Remote {
        /// HTTP status (0 if the request never got a response).
        status: u16,
        /// Problem slug or transport error kind.
        kind: String,
        /// Detail.
        detail: String,
    },

    /// The merge found paths changed differently on both sides.
    #[error("merge conflict on {} path(s): {}", .0.len(), preview(.0))]
    Conflict(Vec<String>),

    /// A batch commit's expected head no longer holds (design 0017): the
    /// branch moved from `expected` to `head`, and, for
    /// [`ExpectedHead::Paths`](crate::ExpectedHead::Paths), some of the
    /// commit's own paths changed in between. Nothing was committed.
    #[error("branch {branch} moved from {expected} to {head}{}", changed(.paths))]
    HeadMoved {
        /// The branch.
        branch: String,
        /// The head the caller expected.
        expected: crate::id::CommitId,
        /// The branch's head when it was checked.
        head: crate::id::CommitId,
        /// The caller's paths that changed, sorted (empty for
        /// [`ExpectedHead::Exact`](crate::ExpectedHead::Exact)).
        paths: Vec<String>,
    },

    /// The commit was garbage-collected: some of its data was deleted, so it
    /// can't be read in full, or used for a branch, tag, reset or merge
    /// (design 0016).
    #[error("commit {0} was garbage-collected: some of its data was deleted")]
    CommitCollected(crate::id::CommitId),
}

fn changed(paths: &[String]) -> String {
    if paths.is_empty() {
        String::new()
    } else {
        format!("; changed: {}", preview(paths))
    }
}

fn preview(paths: &[String]) -> String {
    let mut s = paths.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    if paths.len() > 5 {
        s.push_str(", ...");
    }
    s
}

impl Error {
    pub(crate) fn corrupt(key: impl Into<String>, reason: impl std::fmt::Display) -> Self {
        Self::Corrupt {
            key: key.into(),
            reason: reason.to_string(),
        }
    }

    pub(crate) fn invalid(what: &'static str, value: impl Into<String>) -> Self {
        Self::Invalid {
            what: what.into(),
            value: value.into(),
        }
    }
}
