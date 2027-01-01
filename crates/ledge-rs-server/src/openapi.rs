//! The OpenAPI 3.1 document of the HTTP API (#19), generated from the code
//! with `utoipa` and served unauthenticated at `GET /api/v1/openapi.json`.
//!
//! Handlers build their JSON with `json!`, so the response shapes are
//! described by the types below. `tests/openapi.rs` deserializes real
//! responses into them with `deny_unknown_fields`, so the document can't
//! drift from what the server returns, and compares the document with the
//! committed snapshot `docs/api/openapi.json`.

#![allow(missing_docs, clippy::doc_markdown)] // field docs become the OpenAPI descriptions

use std::collections::BTreeMap;

use serde::Deserialize;
use utoipa::openapi::response::{Response, ResponseBuilder};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityRequirement, SecurityScheme};
use utoipa::openapi::{Content, Ref, RefOr};
use utoipa::{Modify, OpenApi, ToSchema};

use crate::access::{Binding, Role, Subject, SubjectKind};

/// Error slugs (the problem `title`), documented in `docs/errors.md`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorKind {
    NotFound,
    ObjectNotFound,
    AlreadyExists,
    MergeConflict,
    DirtyBranch,
    NoChanges,
    NothingToMerge,
    BranchProtected,
    Forbidden,
    Unauthenticated,
    InvalidArgument,
    BadRequestBody,
    ConcurrentUpdate,
    RangeNotSatisfiable,
    PayloadTooLarge,
    RateLimited,
    DirectReadsUnavailable,
    StorageError,
}

/// An error, as RFC 9457 `application/problem+json`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Problem {
    /// `https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/errors.md#<title>`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Stable machine-readable slug.
    pub title: ErrorKind,
    /// HTTP status.
    pub status: u16,
    /// Human-readable detail.
    pub detail: String,
    /// Conflicting paths (`merge-conflict` only).
    pub paths: Option<Vec<String>>,
}

/// An object version: where the bytes are and what they are.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Physical key of the data, relative to the repository's storage namespace.
    pub address: String,
    pub size: u64,
    /// Hex BLAKE3 of the content.
    pub checksum: String,
    pub content_type: Option<String>,
    /// Last modification, Unix ms.
    pub mtime_ms: i64,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Commit {
    /// Hex BLAKE3 id (64 characters); any unique prefix resolves.
    pub id: String,
    /// Parents, destination first for merges.
    pub parents: Vec<String>,
    pub tree: String,
    pub generation: u64,
    pub message: String,
    /// The authenticated principal that made the commit.
    pub committer: String,
    /// Who authored the change (defaults to the committer).
    pub author: String,
    /// Unix ms.
    pub time_ms: i64,
    pub metadata: BTreeMap<String, String>,
    /// The server's signature (ADR 0009); null for unsigned commits.
    pub signature: Option<CommitSignature>,
}

/// A commit signature (ADR 0009).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CommitSignature {
    /// `ed25519`.
    pub alg: String,
    /// Key id: the first 16 hex characters of BLAKE3(public key).
    pub key: String,
    /// base64url, no padding.
    pub sig: String,
}

/// One trusted public key.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TrustedKey {
    pub key: String,
    pub alg: String,
    /// SPKI PEM.
    pub public_key: String,
}

/// `signing-keys`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SigningKeys {
    /// Id of the key new commits are signed with; null if signing is off.
    pub signing_key: Option<String>,
    pub trusted: Vec<TrustedKey>,
}

/// One signature problem.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SignatureProblem {
    pub commit: String,
    /// `signature-invalid` or `commit-unsigned`.
    pub kind: String,
    pub detail: String,
}

/// `verify` report.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SignatureReport {
    pub commits: u64,
    pub signed: u64,
    pub verified: u64,
    pub trusted_keys: u64,
    pub problems: Vec<SignatureProblem>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Removed,
    Changed,
}

/// One path that differs between two refs.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub path: String,
    pub change: ChangeKind,
    /// Entry on the left (base) side; absent when added.
    pub left: Option<Entry>,
    /// Entry on the right (head) side; absent when removed.
    pub right: Option<Entry>,
}

/// A page of the differences between two commits, sorted by path.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangePage {
    pub changes: Vec<Change>,
    /// Pass as `after` for the next page; absent on the last page.
    pub next: Option<String>,
    /// The commit `base` resolved to. Ask for the next page with it, in case
    /// the ref moves.
    pub base: String,
    /// The commit `head` resolved to.
    pub head: String,
}

/// A comparison: a page, or every change if the request had neither `limit`
/// nor `after`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum Comparison {
    Page(ChangePage),
    All(Vec<Change>),
}

/// How two refs relate.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareCounts {
    /// Commits reachable from the left ref and not from the right one.
    pub ahead: usize,
    /// Commits reachable from the right ref and not from the left one.
    pub behind: usize,
    /// A side has more commits than `limit`: a count equal to the limit
    /// means "at least".
    pub capped: bool,
    /// The best common ancestor; null only if the histories don't meet.
    pub merge_base: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoInfo {
    pub name: String,
    pub default_branch: String,
    pub created_ms: i64,
    /// Branch patterns (`*`, `?`) that accept only merges.
    pub protected_branches: Vec<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub protected_branches: Vec<String>,
}

/// A branch or tag and the commit it points to.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NamedRef {
    pub name: String,
    pub commit: String,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BranchInfo {
    pub name: String,
    pub commit: String,
    pub protected: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedRef {
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
}

/// A page of first-parent history, newest first.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LogPage {
    pub commits: Vec<Commit>,
    /// Pass as `after` for the next page; absent on the last page.
    pub next: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PathEntry {
    pub path: String,
    pub entry: Entry,
}

/// One object located for direct reading (design 0028).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LocatedFile {
    pub path: String,
    pub size: u64,
    /// Hex BLAKE3 of the content.
    pub checksum: String,
    /// Presigned `GET` URL (or opt-in plain bucket URI). Treat as a secret.
    pub url: String,
}

/// Response of `POST /api/v1/repos/{repo}/refs/{reference}/locations` (design 0028).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LocationsResponse {
    /// Commit id the ref resolved to.
    pub commit: String,
    /// Expiration time (Unix ms) for presigned URLs; null for plain bucket URIs.
    pub expires_at: Option<i64>,
    pub files: Vec<LocatedFile>,
    /// Requested paths that did not exist at the resolved ref.
    pub missing: Vec<String>,
}

/// A page of entries, sorted by path.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TreePage {
    pub entries: Vec<PathEntry>,
    /// Sub-directories (ending in `/`), with `delimiter=/`; empty otherwise.
    pub prefixes: Vec<String>,
    /// Pass as `after` for the next page; absent on the last page.
    pub next: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Uploaded {
    pub entry: Entry,
}

/// How many paths an operation changed (copy, move, recursive delete).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Count {
    pub count: u64,
}

/// One integrity problem (design 0007).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FsckProblem {
    /// `ref-corrupt`, `ref-dangling`, `commit-missing`, `commit-corrupt`,
    /// `commit-invalid`, `node-missing`, `node-corrupt`, `node-invalid`,
    /// `staged-corrupt`, `data-missing`, `data-size` or `data-checksum`.
    pub kind: String,
    /// Storage key of the damaged or missing object.
    pub key: String,
    pub detail: String,
}

/// `fsck` report.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FsckReport {
    pub refs: u64,
    pub commits: u64,
    pub nodes: u64,
    pub staged_records: u64,
    pub data_objects: u64,
    pub data_verified: u64,
    /// Refs moved during a run with problems, so it was repeated.
    pub rescanned: bool,
    pub problems: Vec<FsckProblem>,
}

/// `reset` result: the new head after a hard reset; empty otherwise.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResetResult {
    pub commit: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GcReport {
    pub dry_run: bool,
    pub roots: u64,
    pub commits: u64,
    pub live_data: u64,
    pub data_deleted: u64,
    pub data_bytes_deleted: u64,
    pub data_kept_young: u64,
    pub tokens_deleted: u64,
    pub records_deleted: u64,
    pub leaves_scanned: u64,
    pub rescans: u64,
    /// Unreachable commits retired because they lost data in this run (design 0016).
    pub commits_retired: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ScopedRole {
    /// `*` or a repository-name glob.
    pub scope: String,
    pub role: Role,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Whoami {
    pub name: String,
    pub admin: bool,
    /// `oidc`, `service` or `anonymous`.
    pub kind: String,
    /// OIDC groups from the groups claim (empty for service principals).
    pub groups: Vec<String>,
    /// Effective bindings, including implicit ones (admin flag, default role).
    pub roles: Vec<ScopedRole>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyInfo {
    pub id: String,
    pub created_ms: i64,
    /// Optional expiry time, Unix ms (`null` = never expires).
    pub expires_ms: Option<i64>,
    /// Approximate last use time, Unix ms (informational, accurate to ~1 hour).
    pub last_used_ms: Option<i64>,
}

/// An access key returned by `GET /api/v1/keys`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PrincipalKeyInfo {
    pub principal: String,
    pub id: String,
    pub created_ms: i64,
    /// Optional expiry time, Unix ms (`null` = never expires).
    pub expires_ms: Option<i64>,
    /// Approximate last use time, Unix ms (informational, accurate to ~1 hour).
    pub last_used_ms: Option<i64>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PrincipalInfo {
    pub name: String,
    pub admin: bool,
    pub created_ms: i64,
    pub keys: Vec<KeyInfo>,
}

/// A new access key. The secret is shown only here.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewKey {
    pub access_key_id: String,
    pub secret: String,
    /// Optional expiry time, Unix ms (`null` = never expires).
    pub expires_ms: Option<i64>,
}

/// Response of `GET /api/v1/audit` (design 0012, #153).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditLogPage {
    /// Whether the object-storage audit sink is enabled on this server.
    pub storage_enabled: bool,
    /// Matching audit events (`ref`, `request`, `admin`), ordered chronologically.
    pub events: Vec<serde_json::Value>,
}

/// The API description.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "ledge",
        description = "Git-style version control for data lakes: branches, commits, diffs and merges over object storage. Errors are RFC 9457 problem documents; see docs/errors.md. Authorization: ADR 0008.",
        license(name = "MIT OR Apache-2.0", identifier = "MIT OR Apache-2.0"),
    ),
    paths(
        crate::api::probes::whoami, crate::api::probes::signing_keys, crate::api::probes::get_audit, crate::api::history::verify,
        crate::api::principals::list_principals, crate::api::principals::create_principal, crate::api::principals::get_principal,
        crate::api::principals::delete_principal, crate::api::principals::create_key, crate::api::principals::delete_key,
        crate::api::principals::list_keys,
        crate::api::bindings::list_access, crate::api::bindings::grant_access, crate::api::bindings::revoke_access,
        crate::api::repos::list_repos, crate::api::repos::create_repo, crate::api::repos::get_repo, crate::api::repos::delete_repo,
        crate::api::repos::get_settings, crate::api::repos::put_settings,
        crate::api::refs::list_branches, crate::api::refs::create_branch, crate::api::refs::get_branch, crate::api::refs::delete_branch,
        crate::api::objects::put_object, crate::api::objects::delete_object, crate::api::objects::delete_prefix,
        crate::api::objects::copy, crate::api::objects::move_paths, crate::api::history::status,
        crate::api::commits::commit, crate::api::commits::merge, crate::api::commits::reset, crate::api::commits::revert,
        crate::api::refs::list_tags, crate::api::refs::create_tag, crate::api::refs::delete_tag,
        crate::api::history::rev_parse, crate::api::history::log, crate::api::history::tree, crate::api::objects::locations, crate::api::objects::get_object, crate::api::objects::stat,
        crate::api::history::show_commit, crate::api::history::compare, crate::api::history::compare_counts, crate::api::objects::upload, crate::api::maintenance::gc, crate::api::maintenance::fsck,
    ),
    components(schemas(
        Problem, ErrorKind, Entry, Commit, Change, ChangeKind, RepoInfo, Settings, NamedRef, BranchInfo,
        CommitSignature, Count, FsckProblem, FsckReport, GcReport, LocatedFile, LocationsResponse, LogPage, PathEntry, ResetResult, ResolvedRef, ScopedRole, SignatureProblem, SignatureReport, SigningKeys, TreePage, TrustedKey, Uploaded, Whoami,
        KeyInfo, PrincipalKeyInfo, PrincipalInfo, NewKey, crate::api::principals::CreateKey, AuditLogPage, Binding, Subject, SubjectKind, Role,
    )),
    modifiers(&Security, &ErrorResponses),
    tags(
        (name = "identity", description = "Who is calling"),
        (name = "audit", description = "Tamper-evident audit log (global admins; design 0012)"),
        (name = "principals", description = "Service principals and access keys (global admins)"),
        (name = "access", description = "Role bindings (global admins; ADR 0008)"),
        (name = "repositories", description = "Repositories and their settings"),
        (name = "branches", description = "Branches, writes, commits, merges"),
        (name = "tags", description = "Tags"),
        (name = "history", description = "Reading refs, history, trees and objects"),
        (name = "maintenance", description = "Garbage collection"),
    ),
)]
pub struct ApiDoc;

/// The document as pretty-printed JSON (what is served and committed).
///
/// # Panics
/// Never in practice: the document is plain data and always serializes.
#[must_use]
pub fn json() -> String {
    ApiDoc::openapi()
        .to_pretty_json()
        .expect("the OpenAPI document serializes")
}

struct Security;

impl Modify for Security {
    fn modify(&self, api: &mut utoipa::openapi::OpenApi) {
        let c = api.components.get_or_insert_with(Default::default);
        c.add_security_scheme(
            "bearer",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("JWT")
                    .description(Some("An OIDC token from a trusted issuer"))
                    .build(),
            ),
        );
        c.add_security_scheme(
            "accessKey",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Basic)
                    .description(Some("A service principal's access key id and secret"))
                    .build(),
            ),
        );
        api.security = Some(vec![
            SecurityRequirement::new("bearer", Vec::<String>::new()),
            SecurityRequirement::new("accessKey", Vec::<String>::new()),
        ]);
    }
}

fn problem(description: &str) -> Response {
    ResponseBuilder::new()
        .description(description)
        .content(
            "application/problem+json",
            Content::new(Some(RefOr::Ref(Ref::from_schema_name("Problem")))),
        )
        .build()
}

/// Shared error responses, referenced from every operation that lacks its own.
struct ErrorResponses;

impl Modify for ErrorResponses {
    fn modify(&self, api: &mut utoipa::openapi::OpenApi) {
        let common = [
            (
                "400",
                "BadRequest",
                "`bad-request-body`: the request body stream failed",
            ),
            (
                "401",
                "Unauthenticated",
                "`unauthenticated`: missing or invalid credentials",
            ),
            (
                "403",
                "Forbidden",
                "`forbidden`: the caller's role is too low (ADR 0008), or `branch-protected`",
            ),
            (
                "404",
                "NotFound",
                "`not-found` / `object-not-found`. Also returned for repositories the caller has no role in",
            ),
            (
                "409",
                "Conflict",
                "`already-exists`, `merge-conflict` (with `paths`), `dirty-branch`, `no-changes`, `nothing-to-merge` or `direct-reads-unavailable`",
            ),
            (
                "410",
                "CommitCollected",
                "`commit-collected`: the commit was garbage-collected; some of its data was deleted, so it can't be read in full or used for a branch, tag, reset or merge (design 0016)",
            ),
            (
                "413",
                "PayloadTooLarge",
                "`payload-too-large`: the JSON body or the object is over the server's limit (design 0014)",
            ),
            (
                "422",
                "InvalidArgument",
                "`invalid-argument`: malformed name, path, ref or field",
            ),
            (
                "429",
                "RateLimited",
                "`rate-limited`: too many requests by this principal, or too many failed authentications from this address; retry after `Retry-After` seconds (design 0014)",
            ),
            (
                "502",
                "StorageError",
                "`storage-error`: object storage failed",
            ),
            (
                "503",
                "ConcurrentUpdate",
                "`concurrent-update`: lost a race; retry (see `Retry-After`)",
            ),
        ];
        let c = api.components.get_or_insert_with(Default::default);
        for (_, name, desc) in common {
            c.responses.insert(name.to_owned(), RefOr::T(problem(desc)));
        }
        for item in api.paths.paths.values_mut() {
            for (is_get, op) in [
                (true, &mut item.get),
                (false, &mut item.put),
                (false, &mut item.post),
                (false, &mut item.delete),
            ] {
                let Some(op) = op else { continue };
                for (code, name, _) in common {
                    // reads don't send bodies or conflict
                    if is_get && (code == "400" || code == "409" || code == "413") {
                        continue;
                    }
                    op.responses
                        .responses
                        .entry(code.to_owned())
                        .or_insert_with(|| {
                            RefOr::Ref(Ref::new(format!("#/components/responses/{name}")))
                        });
                }
            }
        }
    }
}
