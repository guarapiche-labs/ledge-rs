//! Core of ledge-rs: Git-style version control for data lakes.
//!
//! Repositories, branches, commits, staging, diff and three-way merge over
//! object storage, with no database: immutable metadata is content-addressed,
//! and the few mutable refs are updated with conditional writes.
//!
//! Written from public documentation only; see `CLEAN_ROOM.md` at the
//! repository root. Design: `docs/design/0001-core-data-model.md`.
//!
//! **Storage format:** `FORMAT = 1`, frozen from v0.1.0. Later releases keep
//! reading, verifying and writing `FORMAT = 1` repositories; a golden
//! repository fixture checks this on every build (ADR 0010,
//! `docs/adr/0010-storage-format-v1.md`). The Rust API may still change in
//! `0.x` releases.

#![forbid(unsafe_code)]

pub mod api;
pub mod audit;
pub mod cache;
pub mod catalog;
mod encoding;
pub mod entry;
pub mod error;
#[cfg(test)]
mod format_v1;
pub mod glob;
pub mod id;
pub mod local;
pub mod location;
pub mod model;
pub mod range;
pub mod ref_store;
pub mod repo;
pub mod signing;
pub mod store;
pub mod tree;

pub use api::{ByteStream, Repo, UploadStream, diff_stream, list_stream};
pub use audit::{
    AUDIT_SCHEMA, AuditContext, AuditFilter, AuditKey, AuditProblem, AuditVerifyReport,
    AuditWriter, MAX_BATCH_EVENTS, MIN_AUDIT_SECRET_LEN, RefEvent, RefObserver, format_utc_day,
    parse_since_ms, read_audit_events, verify_audit_log,
};
pub use cache::{Cache, CacheStats};
pub use catalog::Catalog;
pub use entry::Entry;
pub use error::{Error, Result};
pub use glob::glob_match;
pub use id::{CommitId, TreeId};
pub use local::LocalStore;
pub use model::{BranchState, Commit, RepoConfig};
pub use range::ByteRange;
pub use ref_store::RefStore;
pub use repo::{
    AheadBehind, CopyOptions, DEFAULT_RECOVERY_WINDOW_DAYS, DataCheck, FsckOptions, FsckProblem,
    FsckReport, GcOptions, GcReport, HistoryPage, Listing, MergeOptions, MergeQueueOptions,
    MergeStrategy, ObjectOptions, Page, ProblemKind, QueueObserver, QueueRejection, RepoOptions,
    Repository, ResetScope, SignatureProblem, SignatureReport, Tombstone, TombstoneKind,
};
pub use signing::{CommitSignature, PublicKey, SigningKey, TrustedKeys, Verification};
pub use store::{Stats, Store};
pub use tree::{Change, Child, TreeBatch, TreeConfig, Trees};

/// Version of this crate, as published.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_set() {
        assert_ne!(super::VERSION, "");
    }
}
