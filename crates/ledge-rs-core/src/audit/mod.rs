//! Audit events and the tamper-evident object-storage audit log
//! (design 0012, #31 and #153).
//!
//! Core reports every successful change of a branch or tag to an optional
//! [`RefObserver`], with who did it and, when the change came through a
//! service, the request it belonged to. The context travels explicitly on
//! the repository handle ([`Repository::with_context`](crate::Repository::with_context)),
//! never through task-locals, so spawned tasks and retries keep it.
//!
//! [`AuditWriter`], [`read_audit_events`] and [`verify_audit_log`] implement
//! the authoritative object-storage audit log under `<root>/_ledge/audit/`:
//! - batched create-only JSONL objects at
//!   `_ledge/audit/<yyyy-mm-dd>/<replica>/<seq>.jsonl`, each sealed with a
//!   keyed BLAKE3 MAC bound to its storage key and chained to the previous
//!   batch of that replica;
//! - a MAC-sealed replica-stream manifest at `_ledge/audit/streams.json`,
//!   updated by compare-and-swap so deleting an entire `<replica>/` prefix or
//!   truncating a replica's tail is detected by [`verify_audit_log`].
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::id::CommitId;

mod format;
mod key;
mod read;
mod time;
mod verify;
mod writer;

pub use format::{StreamHead, StreamManifest};
pub use key::AuditKey;
pub use read::{AuditFilter, read_audit_events};
pub use time::{format_utc_day, parse_since_ms};
pub use verify::{AuditProblem, AuditVerifyReport, verify_audit_log};
pub use writer::AuditWriter;

/// Schema version of audit events, batch seals and the stream manifest.
pub const AUDIT_SCHEMA: u32 = 1;

/// Minimum length of the integrity secret (`LEDGE_INTEGRITY_KEY`).
pub const MIN_AUDIT_SECRET_LEN: usize = 32;

/// Maximum events written in a single batch before an immediate flush.
pub const MAX_BATCH_EVENTS: usize = 1_000;

pub(super) const AUDIT_PREFIX: &str = "_ledge/audit";
pub(super) const MANIFEST_KEY: &str = "_ledge/audit/streams.json";
pub(super) const KEY_CONTEXT: &str = "ledge audit integrity v1";
pub(super) const CAS_ATTEMPTS: usize = 16;

/// The request a change belongs to, as the service authenticated it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditContext {
    /// The service's request id (`x-request-id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// How the principal authenticated: `oidc`, `service` or `anonymous`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal_kind: Option<String>,
    /// Whether the principal is a global admin.
    #[serde(default)]
    pub admin: bool,
}

/// One successful change of a branch or tag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefEvent {
    /// Repository name (empty outside a catalog).
    pub repo: String,
    /// `branch:<name>` or `tag:<name>`.
    #[serde(rename = "ref")]
    pub reference: String,
    /// `create`, `delete`, `commit`, `merge`, `revert`, `reset`, `reset-hard`.
    pub op: &'static str,
    /// Commit before (`None` for a new ref).
    pub before: Option<CommitId>,
    /// Commit after (`None` for a deleted ref).
    pub after: Option<CommitId>,
    /// Who made the change (the handle's committer).
    pub committer: String,
    /// The author claimed, if different.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// The request, when the change came through a service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<AuditContext>,
    /// Paths changed, sorted, if there were at most
    /// [`RepoOptions::audit_max_paths`](crate::RepoOptions::audit_max_paths).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// How many paths changed, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<usize>,
    /// The change set was known but too large to list.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub paths_truncated: bool,
    /// The head a batch commit was based on, if it named one (design 0017).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_head: Option<CommitId>,
    /// A batch commit's check of that head: `paths`, `exact` or `any`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<&'static str>,
}

/// Receives [`RefEvent`]s. Called after the ref moved, on the task that
/// moved it: implementations must not block (queue the event instead).
pub trait RefObserver: Send + Sync + fmt::Debug {
    /// A branch or tag changed.
    fn ref_moved(&self, event: &RefEvent);
}
