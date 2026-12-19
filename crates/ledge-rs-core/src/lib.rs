//! Core of ledge-rs: Git-style version control for data lakes.
//!
//! Repositories, branches, commits, staging, diff and three-way merge over
//! object storage, with no database: immutable metadata is content-addressed,
//! and the few mutable refs are updated with conditional writes.
//!
//! Written from public documentation only; see `CLEAN_ROOM.md` at the
//! repository root. Design: `docs/design/0001-core-data-model.md`.
//!
//! **Status: prototype.** The API and the storage format will change.

#![forbid(unsafe_code)]

pub mod api;
pub mod catalog;
mod encoding;
pub mod entry;
pub mod error;
pub mod glob;
pub mod id;
pub mod local;
pub mod location;
pub mod model;
pub mod range;
pub mod repo;
pub mod signing;
pub mod store;
pub mod tree;

pub use api::{ByteStream, Repo, UploadStream};
pub use catalog::Catalog;
pub use entry::Entry;
pub use error::{Error, Result};
pub use glob::glob_match;
pub use id::{CommitId, TreeId};
pub use local::LocalStore;
pub use model::{BranchState, Commit, RepoConfig};
pub use range::ByteRange;
pub use repo::{
    CopyOptions, DataCheck, FsckOptions, FsckProblem, FsckReport, GcOptions, GcReport, HistoryPage,
    Listing, MergeOptions, MergeStrategy, ObjectOptions, ProblemKind, RepoOptions, Repository,
    ResetScope, SignatureProblem, SignatureReport,
};
pub use signing::{CommitSignature, PublicKey, SigningKey, TrustedKeys, Verification};
pub use store::{Stats, Store};
pub use tree::{Change, Child, TreeConfig, Trees};

/// Version of this crate, as published.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_set() {
        assert_ne!(super::VERSION, "");
    }
}
