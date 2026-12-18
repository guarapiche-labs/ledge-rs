//! Authorization: roles bound to subjects at global or repository scope (ADR 0008).
//!
//! Bindings live in one JSON document next to the principals,
//! `<root>/_ledge-server/access/bindings.json`, replaced by compare-and-swap.
//! Each pod caches it for [`CACHE_TTL`]; the pod that changes it refreshes
//! immediately.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use ledge_rs_core::{Error, Store};
use serde::{Deserialize, Serialize};

use crate::identity::Principal;

const KEY: &str = "access/bindings.json";
const MAX_ATTEMPTS: usize = 16;
/// How long a pod trusts its cached bindings.
pub const CACHE_TTL: Duration = Duration::from_secs(10);

/// What a principal may do in a repository. Each role includes the ones before it.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Read everything.
    Reader,
    /// Change unprotected branches; create branches and tags.
    Writer,
    /// Also act on protected branches; delete tags.
    Maintainer,
    /// Settings, GC, deletion; at global scope also principals and bindings.
    Admin,
}

impl Role {
    /// Lowercase name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Reader => "reader",
            Role::Writer => "writer",
            Role::Maintainer => "maintainer",
            Role::Admin => "admin",
        }
    }
}

impl std::str::FromStr for Role {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        match s {
            "reader" => Ok(Role::Reader),
            "writer" => Ok(Role::Writer),
            "maintainer" => Ok(Role::Maintainer),
            "admin" => Ok(Role::Admin),
            other => Err(Error::Invalid {
                what: "role (reader, writer, maintainer, admin)",
                value: other.to_owned(),
            }),
        }
    }
}

/// Who a binding applies to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SubjectKind {
    /// An OIDC principal, by name (the configured name claim).
    User,
    /// Members of an OIDC group (groups claim).
    Group,
    /// A ledge service principal.
    Service,
}

/// A subject: kind and name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Subject {
    /// Kind.
    pub kind: SubjectKind,
    /// Name.
    pub name: String,
}

impl Subject {
    fn matches(&self, p: &Principal) -> bool {
        match self.kind {
            SubjectKind::User => p.kind == "oidc" && p.name == self.name,
            SubjectKind::Service => p.kind == "service" && p.name == self.name,
            SubjectKind::Group => p.groups.contains(&self.name),
        }
    }
}

/// A role granted to a subject at a scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Binding {
    /// Identifier (for revocation).
    pub id: String,
    /// Who.
    pub subject: Subject,
    /// What.
    pub role: Role,
    /// Where: `*` (global) or a repository-name glob (`*`, `?`).
    pub scope: String,
    /// Who granted it.
    pub created_by: String,
    /// When, Unix ms.
    pub created_ms: i64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Document {
    #[serde(default)]
    bindings: Vec<Binding>,
    /// Integrity MAC (see [`crate::integrity`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mac: Option<String>,
}

impl crate::integrity::Sealed for Document {
    fn mac_mut(&mut self) -> &mut Option<String> {
        &mut self.mac
    }
}

/// `*` and `?` glob over repository names.
#[must_use]
pub fn glob(pattern: &str, name: &str) -> bool {
    fn m(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => m(&p[1..], n) || (!n.is_empty() && m(p, &n[1..])),
            (Some(b'?'), Some(_)) => m(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => m(&p[1..], &n[1..]),
            _ => false,
        }
    }
    m(pattern.as_bytes(), name.as_bytes())
}

fn validate_scope(scope: &str) -> Result<(), Error> {
    let ok = !scope.is_empty()
        && scope.len() <= 63
        && scope
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-*?".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid {
            what: "scope (`*` or a repository-name glob: [a-z0-9-*?])",
            value: scope.to_owned(),
        })
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn new_id() -> String {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("OS random number generator");
    b.iter().fold(String::with_capacity(16), |mut s, x| {
        use std::fmt::Write as _;
        let _ = write!(s, "{x:02x}");
        s
    })
}

/// Role bindings and the authorization decision.
#[derive(Debug)]
pub struct Access {
    store: Store,
    default_role: Option<Role>,
    integrity: Option<std::sync::Arc<crate::integrity::Integrity>>,
    cache: Mutex<Option<(Instant, Vec<Binding>)>>,
}

impl Access {
    /// Bindings stored in `store` (the `_ledge-server` namespace).
    #[must_use]
    pub fn new(store: Store) -> Self {
        Self {
            store,
            default_role: None,
            integrity: None,
            cache: Mutex::new(None),
        }
    }

    /// MAC the bindings document, and ignore it unless its MAC is valid.
    #[must_use]
    pub fn with_integrity(
        mut self,
        integrity: Option<std::sync::Arc<crate::integrity::Integrity>>,
    ) -> Self {
        self.integrity = integrity;
        self
    }

    /// Startup pass (integrity on): reseal a document MAC'd with the
    /// previous key, and adopt an unsealed one if `adopt_unsealed`.
    /// Returns what happened, for the log.
    pub async fn reseal(&self, adopt_unsealed: bool) -> Result<Option<&'static str>, Error> {
        let Some(i) = self.integrity.as_deref() else {
            return Ok(None);
        };
        let Some((b, v)) = self.store.get(KEY).await? else {
            return Ok(None);
        };
        let doc: Document = serde_json::from_slice(&b).map_err(|e| Error::Corrupt {
            key: KEY.into(),
            reason: e.to_string(),
        })?;
        let seal = i.check(
            KEY,
            &crate::integrity::Sealed::body(&doc),
            doc.mac.as_deref(),
        );
        let action = match seal {
            crate::integrity::Seal::Current => return Ok(None),
            crate::integrity::Seal::Previous => "resealed (previous key)",
            crate::integrity::Seal::Unsealed if adopt_unsealed => "adopted (was unsealed)",
            crate::integrity::Seal::Unsealed | crate::integrity::Seal::Invalid => {
                crate::integrity::rejected("bindings", KEY, seal);
                return Ok(Some("ignored (no valid MAC)"));
            }
        };
        let bytes = crate::integrity::encode(Some(i), KEY, &doc);
        if self.store.put_if_match(KEY, bytes, &v).await?.is_none() {
            return Err(Error::ConcurrentUpdate("role bindings".into()));
        }
        Ok(Some(action))
    }

    /// Grant `role` at global scope to every authenticated principal (`LEDGE_DEFAULT_ROLE`).
    #[must_use]
    pub fn with_default_role(mut self, role: Option<Role>) -> Self {
        self.default_role = role;
        self
    }

    /// See [`Access::with_default_role`].
    pub fn set_default_role(&mut self, role: Option<Role>) {
        self.default_role = role;
    }

    fn cached(&self) -> Option<Vec<Binding>> {
        let c = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        c.as_ref()
            .filter(|(at, _)| at.elapsed() < CACHE_TTL)
            .map(|(_, b)| b.clone())
    }

    fn remember(&self, b: Vec<Binding>) {
        *self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((Instant::now(), b));
    }

    /// The bindings document. Without a valid MAC (integrity on) it counts
    /// as empty: fail closed. Its version is still returned, so the next
    /// grant replaces it with a sealed document.
    async fn read(&self) -> Result<(Document, Option<ledge_rs_core::store::Version>), Error> {
        match self.store.get(KEY).await? {
            Some((b, v)) => {
                let doc: Document = serde_json::from_slice(&b).map_err(|e| Error::Corrupt {
                    key: KEY.into(),
                    reason: e.to_string(),
                })?;
                match crate::integrity::check(self.integrity.as_deref(), KEY, &doc) {
                    Some(seal) if !seal.trusted() => {
                        crate::integrity::rejected("bindings", KEY, seal);
                        Ok((Document::default(), Some(v)))
                    }
                    _ => Ok((doc, Some(v))),
                }
            }
            None => Ok((Document::default(), None)),
        }
    }

    /// All bindings (cached up to [`CACHE_TTL`]).
    pub async fn list(&self) -> Result<Vec<Binding>, Error> {
        if let Some(b) = self.cached() {
            return Ok(b);
        }
        let (doc, _) = self.read().await?;
        self.remember(doc.bindings.clone());
        Ok(doc.bindings)
    }

    async fn update(
        &self,
        f: impl Fn(&mut Vec<Binding>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        for _ in 0..MAX_ATTEMPTS {
            let (mut doc, version) = self.read().await?;
            f(&mut doc.bindings)?;
            let bytes = crate::integrity::encode(self.integrity.as_deref(), KEY, &doc);
            let done = match &version {
                Some(v) => self.store.put_if_match(KEY, bytes, v).await?.is_some(),
                None => self.store.put_if_absent(KEY, bytes).await?,
            };
            if done {
                self.remember(doc.bindings);
                return Ok(());
            }
        }
        Err(Error::ConcurrentUpdate("role bindings".into()))
    }

    /// Grant `role` to `subject` at `scope`. Granting an existing binding returns it.
    pub async fn grant(
        &self,
        subject: Subject,
        role: Role,
        scope: &str,
        by: &str,
    ) -> Result<Binding, Error> {
        validate_scope(scope)?;
        if subject.name.is_empty() || subject.name.len() > 256 {
            return Err(Error::Invalid {
                what: "subject name (1-256 chars)",
                value: subject.name,
            });
        }
        let new = Binding {
            id: new_id(),
            subject,
            role,
            scope: scope.to_owned(),
            created_by: by.to_owned(),
            created_ms: now_ms(),
        };
        let out = Mutex::new(new.clone());
        self.update(|bs| {
            if let Some(b) = bs
                .iter()
                .find(|b| b.subject == new.subject && b.role == new.role && b.scope == new.scope)
            {
                *out.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = b.clone();
            } else {
                bs.push(new.clone());
            }
            Ok(())
        })
        .await?;
        Ok(out
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Revoke a binding.
    pub async fn revoke(&self, id: &str) -> Result<Binding, Error> {
        let removed = Mutex::new(None);
        self.update(|bs| {
            let i = bs
                .iter()
                .position(|b| b.id == id)
                .ok_or_else(|| Error::NotFound(format!("binding {id}")))?;
            *removed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bs.remove(i));
            Ok(())
        })
        .await?;
        removed
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ok_or_else(|| Error::NotFound(format!("binding {id}")))
    }

    /// Bindings that apply to `p`, plus the implicit ones (admin flag, default role).
    pub async fn bindings_for(&self, p: &Principal) -> Result<Vec<(String, Role)>, Error> {
        let mut out = Vec::new();
        if p.admin {
            out.push(("*".to_owned(), Role::Admin));
        }
        if let Some(r) = self.default_role {
            out.push(("*".to_owned(), r));
        }
        for b in self.list().await? {
            if b.subject.matches(p) {
                out.push((b.scope, b.role));
            }
        }
        Ok(out)
    }

    /// The highest role `p` has in repository `repo`, if any.
    pub async fn role(&self, p: &Principal, repo: &str) -> Result<Option<Role>, Error> {
        Ok(self
            .bindings_for(p)
            .await?
            .into_iter()
            .filter(|(scope, _)| glob(scope, repo))
            .map(|(_, r)| r)
            .max())
    }

    /// `true` if `p` is an admin at global scope (`*`).
    pub async fn is_global_admin(&self, p: &Principal) -> Result<bool, Error> {
        Ok(self
            .bindings_for(p)
            .await?
            .iter()
            .any(|(scope, r)| scope == "*" && *r == Role::Admin))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn principal(kind: &'static str, name: &str, groups: &[&str]) -> Principal {
        Principal {
            name: name.into(),
            admin: false,
            kind,
            groups: groups.iter().map(|g| (*g).to_owned()).collect(),
        }
    }

    fn access() -> Access {
        let store = Store::new(
            Arc::new(object_store::memory::InMemory::new()),
            "_ledge-server",
        );
        Access::new(store)
    }

    fn subject(kind: SubjectKind, name: &str) -> Subject {
        Subject {
            kind,
            name: name.into(),
        }
    }

    #[tokio::test]
    async fn highest_matching_role_wins() {
        let a = access();
        let ci = principal("service", "ci", &[]);
        assert_eq!(a.role(&ci, "bronze-sales").await.unwrap(), None);
        a.grant(
            subject(SubjectKind::Service, "ci"),
            Role::Reader,
            "*",
            "admin",
        )
        .await
        .unwrap();
        a.grant(
            subject(SubjectKind::Service, "ci"),
            Role::Writer,
            "bronze-*",
            "admin",
        )
        .await
        .unwrap();
        assert_eq!(
            a.role(&ci, "bronze-sales").await.unwrap(),
            Some(Role::Writer)
        );
        assert_eq!(a.role(&ci, "gold").await.unwrap(), Some(Role::Reader));
        assert!(!a.is_global_admin(&ci).await.unwrap());
        // same name, other kind: no match
        let user_ci = principal("oidc", "ci", &[]);
        assert_eq!(a.role(&user_ci, "gold").await.unwrap(), None);
    }

    #[tokio::test]
    async fn groups_defaults_and_admin_flag() {
        let a = access().with_default_role(Some(Role::Reader));
        let alice = principal("oidc", "alice@example.com", &["data-eng"]);
        assert_eq!(a.role(&alice, "x").await.unwrap(), Some(Role::Reader));
        a.grant(
            subject(SubjectKind::Group, "data-eng"),
            Role::Maintainer,
            "silver",
            "admin",
        )
        .await
        .unwrap();
        assert_eq!(
            a.role(&alice, "silver").await.unwrap(),
            Some(Role::Maintainer)
        );
        let mut root = principal("service", "root", &[]);
        root.admin = true;
        assert!(a.is_global_admin(&root).await.unwrap());
        assert_eq!(a.role(&root, "anything").await.unwrap(), Some(Role::Admin));
    }

    #[tokio::test]
    async fn grant_is_idempotent_and_revoke_removes() {
        let a = access();
        let s = subject(SubjectKind::User, "bob@example.com");
        let b1 = a
            .grant(s.clone(), Role::Writer, "gold", "admin")
            .await
            .unwrap();
        let b2 = a
            .grant(s.clone(), Role::Writer, "gold", "admin")
            .await
            .unwrap();
        assert_eq!(b1.id, b2.id);
        assert_eq!(a.list().await.unwrap().len(), 1);
        a.revoke(&b1.id).await.unwrap();
        assert_eq!(a.list().await.unwrap(), []);
        assert!(matches!(a.revoke(&b1.id).await, Err(Error::NotFound(_))));
        assert!(matches!(
            a.grant(s, Role::Reader, "Bad Scope", "admin").await,
            Err(Error::Invalid { .. })
        ));
    }

    #[test]
    fn globs() {
        assert!(glob("*", "anything"));
        assert!(glob("bronze-*", "bronze-sales"));
        assert!(!glob("bronze-*", "silver"));
        assert!(glob("team-?", "team-a"));
        assert!(!glob("team-?", "team-ab"));
    }
}
