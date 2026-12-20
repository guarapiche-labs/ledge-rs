//! Audit events for ref moves (design 0012, #31).
//!
//! Core reports every successful change of a branch or tag to an optional
//! [`RefObserver`], with who did it and, when the change came through a
//! service, the request it belonged to. The context travels explicitly on
//! the repository handle ([`Repository::with_context`](crate::Repository::with_context)),
//! never through task-locals, so spawned tasks and retries keep it. Sinks
//! (log, storage) live in the service.

use serde::Serialize;

use crate::id::CommitId;

/// The request a change belongs to, as the service authenticated it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AuditContext {
    /// The service's request id (`x-request-id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// How the principal authenticated: `oidc`, `service` or `anonymous`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal_kind: Option<String>,
    /// Whether the principal is a global admin.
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
}

/// Receives [`RefEvent`]s. Called after the ref moved, on the task that
/// moved it: implementations must not block (queue the event instead).
pub trait RefObserver: Send + Sync + std::fmt::Debug {
    /// A branch or tag changed.
    fn ref_moved(&self, event: &RefEvent);
}
