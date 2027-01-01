//! Service principals: ledge-managed identities with access keys.
//!
//! Stored in the bucket, next to the repositories:
//!
//! ```text
//! <root>/_ledge-server/principals/<name>.json   ServicePrincipal (CAS updates)
//! <root>/_ledge-server/keys/<access_key_id>     KeyIndex -> principal (create-only)
//! <root>/_ledge-server/key-usage/<access_key_id> KeyUsage (last_used_ms, unsealed)
//! ```
//!
//! Secrets are shown once at creation and stored only as Argon2id PHC hashes.
//! With an integrity key, principal records carry a MAC and records without
//! a valid one are ignored ([`crate::integrity`]). The key index needs none:
//! a key only authenticates if the (MAC'd) principal record lists it.
//! Key usage is stored separately and unsealed: it is informational only and
//! never trusted for authentication or expiry.

use std::collections::HashMap;
use std::sync::Arc;

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use base64::Engine;
use bytes::Bytes;
use futures::StreamExt;
use ledge_rs_core::{Error, Store};
use object_store::ObjectStore;
use serde::{Deserialize, Serialize};

const MAX_ATTEMPTS: usize = 16;
const USAGE_LIST_CONCURRENCY: usize = 16;

/// Warn when a key in use expires within this window (14 days, in Unix ms).
pub const EXPIRY_WARN_WINDOW_MS: i64 = 14 * 86_400 * 1_000;

/// A ledge-managed identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServicePrincipal {
    /// Name, recorded as committer.
    pub name: String,
    /// May manage principals and repository settings.
    pub admin: bool,
    /// Creation time, Unix ms.
    pub created_ms: i64,
    /// Access keys.
    #[serde(default)]
    pub keys: Vec<AccessKey>,
    /// Integrity MAC (see [`crate::integrity`]); not part of the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
}

impl crate::integrity::Sealed for ServicePrincipal {
    fn mac_mut(&mut self) -> &mut Option<String> {
        &mut self.mac
    }
}

/// One access key of a principal (the secret is only kept hashed).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessKey {
    /// Public identifier (like a username).
    pub id: String,
    /// Argon2id PHC string of the secret.
    pub secret_hash: String,
    /// Creation time, Unix ms.
    pub created_ms: i64,
    /// Optional expiry time, Unix ms (`None` = never expires).
    /// Omitted when `None` so existing MAC'd records keep their exact bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<i64>,
}

impl AccessKey {
    /// Whether this key has expired at `now_ms`.
    #[must_use]
    pub fn is_expired_at(&self, now_ms: i64) -> bool {
        self.expires_ms.is_some_and(|exp| now_ms >= exp)
    }

    /// Whether this key is still valid at `now_ms` and expires within `window_ms`.
    #[must_use]
    pub fn expires_within(&self, now_ms: i64, window_ms: i64) -> bool {
        self.expires_ms
            .is_some_and(|exp| now_ms < exp && exp.saturating_sub(now_ms) <= window_ms)
    }
}

#[derive(Serialize, Deserialize)]
struct KeyIndex {
    principal: String,
}

#[derive(Serialize, Deserialize)]
struct KeyUsage {
    last_used_ms: i64,
}

/// A verified access key and the principal that owns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedKey {
    /// The owning principal.
    pub principal: ServicePrincipal,
    /// Public identifier of the key that authenticated.
    pub key_id: String,
    /// Optional expiry time of that key, Unix ms.
    pub expires_ms: Option<i64>,
}

/// A newly created key; the only time the secret is visible.
#[derive(Clone, Debug, Serialize)]
pub struct NewKey {
    /// Public identifier.
    pub access_key_id: String,
    /// Secret (store it now; it cannot be recovered).
    pub secret: String,
    /// Optional expiry time, Unix ms.
    pub expires_ms: Option<i64>,
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn random(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("OS random number generator");
    buf
}

/// `LK` + 18 base32 characters (90 random bits), e.g. `LK4F2Q…`.
fn new_key_id() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let r = random(18);
    let tail: String = r
        .iter()
        .map(|b| ALPHABET[usize::from(b % 32)] as char)
        .collect();
    format!("LK{tail}")
}

/// 40 URL-safe characters (240 random bits).
fn new_secret() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random(30))
}

/// Concurrent Argon2 runs per process. Each one holds about 19 MiB (the
/// `argon2` default), and Tokio's blocking pool would otherwise run up to
/// 512 at once (design 0014).
static ARGON2_SLOTS: std::sync::LazyLock<tokio::sync::Semaphore> = std::sync::LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    tokio::sync::Semaphore::new(cpus.max(2))
});

/// Counts one waiter in a gauge for as long as it lives (RC-10).
struct Waiting(metrics::Gauge);

impl Waiting {
    fn new(gauge: metrics::Gauge) -> Self {
        gauge.increment(1.0);
        Self(gauge)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.decrement(1.0);
    }
}

/// A permit from `slots`, counting the wait in `waiting`. The count is undone
/// however the wait ends: with a permit, an error, or the request being
/// cancelled while it waits (a client that disconnects), which used to leave
/// the gauge one too high for good (RC-10).
async fn acquire_counted(
    slots: &tokio::sync::Semaphore,
    waiting: metrics::Gauge,
) -> Result<tokio::sync::SemaphorePermit<'_>, tokio::sync::AcquireError> {
    let _waiting = Waiting::new(waiting);
    slots.acquire().await
}

/// Run `f` (an Argon2 hash or check) on a blocking thread, at most
/// [`ARGON2_SLOTS`] at a time.
async fn argon2<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Error> {
    let waiting = metrics::gauge!("ledge_auth_verifications_waiting");
    let _permit = acquire_counted(&ARGON2_SLOTS, waiting)
        .await
        .map_err(|e| corrupt("argon2", e))?;
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| corrupt("argon2", e))
}

fn hash_secret(secret: &str) -> Result<String, Error> {
    Argon2::default()
        .hash_password(secret.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| Error::Invalid {
            what: "secret".into(),
            value: e.to_string(),
        })
}

fn verify_secret(secret: &str, phc: &str) -> bool {
    PasswordHash::new(phc).is_ok_and(|h| {
        Argon2::default()
            .verify_password(secret.as_bytes(), &h)
            .is_ok()
    })
}

/// Principal names: `[a-z0-9-]`, 2-63 chars (no `@`, so they never collide with OIDC emails).
pub fn validate_principal_name(name: &str) -> Result<(), Error> {
    let ok = (2..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid {
            what: "principal name ([a-z0-9-], 2-63 chars)".into(),
            value: name.to_owned(),
        })
    }
}

fn validate_key_id(id: &str) -> Result<(), Error> {
    if (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Ok(())
    } else {
        Err(Error::Invalid {
            what: "access key id ([A-Za-z0-9], 16-64 chars)".into(),
            value: id.to_owned(),
        })
    }
}

fn to_json<T: Serialize>(v: &T) -> Bytes {
    Bytes::from(serde_json::to_vec(v).expect("serializable"))
}

fn corrupt(key: &str, e: impl std::fmt::Display) -> Error {
    Error::Corrupt {
        key: key.to_owned(),
        reason: e.to_string(),
    }
}

/// Reads and writes principals in the bucket.
#[derive(Clone, Debug)]
pub struct PrincipalStore {
    store: Store,
    integrity: Option<Arc<crate::integrity::Integrity>>,
}

impl PrincipalStore {
    /// Principals under `<root>/_ledge-server/`.
    #[must_use]
    pub fn new(store: Arc<dyn ObjectStore>, root: &str) -> Self {
        let root = root.trim_matches('/');
        let ns = if root.is_empty() {
            "_ledge-server".to_owned()
        } else {
            format!("{root}/_ledge-server")
        };
        Self {
            store: Store::new(store, ns),
            integrity: None,
        }
    }

    /// MAC principal records, and ignore those without a valid MAC.
    #[must_use]
    pub fn with_integrity(mut self, integrity: Option<Arc<crate::integrity::Integrity>>) -> Self {
        self.integrity = integrity;
        self
    }

    /// The integrity keys, if on (shared with role bindings).
    #[must_use]
    pub fn integrity(&self) -> Option<Arc<crate::integrity::Integrity>> {
        self.integrity.clone()
    }

    fn encode(&self, p: &ServicePrincipal) -> Bytes {
        crate::integrity::encode(self.integrity.as_deref(), &Self::principal_key(&p.name), p)
    }

    /// Startup pass (integrity on): reseal records MAC'd with the previous
    /// key, and adopt unsealed ones if `adopt_unsealed`. Returns
    /// `(name, what happened)` for the log.
    pub async fn reseal(&self, adopt_unsealed: bool) -> Result<Vec<(String, &'static str)>, Error> {
        let Some(i) = self.integrity.as_deref() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for key in self.store.list("principals").await? {
            let Some(name) = key
                .strip_prefix("principals/")
                .and_then(|k| k.strip_suffix(".json"))
            else {
                continue;
            };
            let Some((b, v)) = self.store.get(&key).await? else {
                continue;
            };
            let Ok(p) = serde_json::from_slice::<ServicePrincipal>(&b) else {
                out.push((name.to_owned(), "ignored (does not decode)"));
                continue;
            };
            let seal = i.check(&key, &crate::integrity::Sealed::body(&p), p.mac.as_deref());
            let action = match seal {
                crate::integrity::Seal::Current => continue,
                crate::integrity::Seal::Previous => "resealed (previous key)",
                crate::integrity::Seal::Unsealed if adopt_unsealed && p.name == name => {
                    "adopted (was unsealed)"
                }
                _ => {
                    crate::integrity::rejected("principal", &key, seal);
                    out.push((name.to_owned(), "ignored (no valid MAC)"));
                    continue;
                }
            };
            if self
                .store
                .put_if_match(&key, self.encode(&p), &v)
                .await?
                .is_some()
            {
                out.push((name.to_owned(), action));
            }
        }
        Ok(out)
    }

    /// The `_ledge-server` namespace (shared with role bindings).
    #[must_use]
    pub fn namespace(&self) -> Store {
        self.store.clone()
    }

    fn principal_key(name: &str) -> String {
        format!("principals/{name}.json")
    }

    fn key_index(id: &str) -> String {
        format!("keys/{id}")
    }

    fn key_usage(id: &str) -> String {
        format!("key-usage/{id}")
    }

    /// Record when `id` was last used (unsealed, informational only).
    pub async fn record_last_used(&self, id: &str, at_ms: i64) -> Result<(), Error> {
        validate_key_id(id)?;
        let usage = KeyUsage {
            last_used_ms: at_ms,
        };
        self.store.put(&Self::key_usage(id), to_json(&usage)).await
    }

    /// Last recorded use of `id` in Unix ms, if any. Missing or corrupt
    /// records are treated as unknown (`Ok(None)`).
    pub async fn last_used(&self, id: &str) -> Result<Option<i64>, Error> {
        validate_key_id(id)?;
        self.read_usage(&Self::key_usage(id)).await
    }

    async fn read_usage(&self, key: &str) -> Result<Option<i64>, Error> {
        let Some((b, _)) = self.store.get(key).await? else {
            return Ok(None);
        };
        match serde_json::from_slice::<KeyUsage>(&b) {
            Ok(u) => Ok(Some(u.last_used_ms)),
            Err(e) => {
                tracing::warn!(key, "ignoring corrupt access key usage record: {e}");
                Ok(None)
            }
        }
    }

    /// Last recorded use times for all keys with usage records. Missing or
    /// corrupt records are ignored.
    pub async fn last_used_map(&self) -> Result<HashMap<String, i64>, Error> {
        let keys = self.store.list("key-usage").await?;
        let entries: Vec<(String, Option<i64>)> =
            futures::stream::iter(keys.into_iter().filter_map(|key| {
                let id = key.strip_prefix("key-usage/")?.to_owned();
                Some((id, key))
            }))
            .map(|(id, key)| async move {
                let at = self.read_usage(&key).await?;
                Ok::<_, Error>((id, at))
            })
            .buffer_unordered(USAGE_LIST_CONCURRENCY)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<_, _>>()?;
        Ok(entries
            .into_iter()
            .filter_map(|(id, at)| at.map(|ms| (id, ms)))
            .collect())
    }

    async fn read(
        &self,
        name: &str,
    ) -> Result<Option<(ServicePrincipal, ledge_rs_core::store::Version)>, Error> {
        let key = Self::principal_key(name);
        match self.store.get(&key).await? {
            Some((b, v)) => {
                let p: ServicePrincipal =
                    serde_json::from_slice(&b).map_err(|e| corrupt(&key, e))?;
                match crate::integrity::check(self.integrity.as_deref(), &key, &p) {
                    Some(seal) if !seal.trusted() => {
                        crate::integrity::rejected("principal", &key, seal);
                        Ok(None)
                    }
                    // The name inside must match the file (unsealed, integrity off).
                    _ if p.name != name => Ok(None),
                    _ => Ok(Some((p, v))),
                }
            }
            None => Ok(None),
        }
    }

    /// One principal.
    pub async fn get(&self, name: &str) -> Result<ServicePrincipal, Error> {
        validate_principal_name(name)?;
        self.read(name)
            .await?
            .map(|(p, _)| p)
            .ok_or_else(|| Error::NotFound(format!("principal {name}")))
    }

    /// All principals, sorted by name.
    pub async fn list(&self) -> Result<Vec<ServicePrincipal>, Error> {
        let mut out = Vec::new();
        for key in self.store.list("principals").await? {
            if let Some(name) = key
                .strip_prefix("principals/")
                .and_then(|k| k.strip_suffix(".json"))
                && let Some((p, _)) = self.read(name).await?
            {
                out.push(p);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Create a principal without keys.
    pub async fn create(&self, name: &str, admin: bool) -> Result<ServicePrincipal, Error> {
        validate_principal_name(name)?;
        let p = ServicePrincipal {
            name: name.to_owned(),
            admin,
            created_ms: now_ms(),
            keys: vec![],
            mac: None,
        };
        if self
            .store
            .put_if_absent(&Self::principal_key(name), self.encode(&p))
            .await?
        {
            Ok(p)
        } else {
            Err(Error::AlreadyExists(format!("principal {name}")))
        }
    }

    /// Delete a principal and all its keys. A record that is ignored for
    /// lack of a valid MAC can be deleted too (its keys can't be trusted,
    /// so their index entries are left; they authenticate nothing).
    pub async fn delete(&self, name: &str) -> Result<Vec<String>, Error> {
        validate_principal_name(name)?;
        let key = Self::principal_key(name);
        let Some(p) = self.read(name).await?.map(|(p, _)| p) else {
            if self.store.get(&key).await?.is_some() {
                self.store.delete(&key).await?;
                return Ok(Vec::new());
            }
            return Err(Error::NotFound(format!("principal {name}")));
        };
        self.store.delete(&key).await?;
        let ids: Vec<String> = p.keys.into_iter().map(|k| k.id).collect();
        for id in &ids {
            self.store.delete(&Self::key_index(id)).await?;
            if let Err(e) = self.store.delete(&Self::key_usage(id)).await {
                tracing::warn!(
                    principal = name,
                    key = id,
                    "failed to delete key usage: {e}"
                );
            }
        }
        Ok(ids)
    }

    async fn update(
        &self,
        name: &str,
        f: impl Fn(&mut ServicePrincipal) -> Result<(), Error>,
    ) -> Result<(), Error> {
        for _ in 0..MAX_ATTEMPTS {
            let (mut p, v) = self
                .read(name)
                .await?
                .ok_or_else(|| Error::NotFound(format!("principal {name}")))?;
            f(&mut p)?;
            if self
                .store
                .put_if_match(&Self::principal_key(name), self.encode(&p), &v)
                .await?
                .is_some()
            {
                return Ok(());
            }
        }
        Err(Error::ConcurrentUpdate(format!("principal {name}")))
    }

    async fn add_key(
        &self,
        name: &str,
        id: &str,
        secret: &str,
        expires_ms: Option<i64>,
    ) -> Result<(), Error> {
        validate_key_id(id)?;
        if let Some(exp) = expires_ms
            && exp <= now_ms()
        {
            return Err(Error::Invalid {
                what: "expires_ms (must be in the future)".into(),
                value: exp.to_string(),
            });
        }
        self.get(name).await?;
        let secret_hash = argon2({
            let s = secret.to_owned();
            move || hash_secret(&s)
        })
        .await??;
        // The index is create-only, so a key id can never belong to two principals.
        let index = KeyIndex {
            principal: name.to_owned(),
        };
        if !self
            .store
            .put_if_absent(&Self::key_index(id), to_json(&index))
            .await?
        {
            return Err(Error::AlreadyExists(format!("access key {id}")));
        }
        let key = AccessKey {
            id: id.to_owned(),
            secret_hash,
            created_ms: now_ms(),
            expires_ms,
        };
        let res = self
            .update(name, |p| {
                p.keys.push(key.clone());
                Ok(())
            })
            .await;
        if res.is_err() {
            let _ = self.store.delete(&Self::key_index(id)).await;
        }
        res
    }

    /// Create an access key for `name` with no expiry; the secret is returned once.
    pub async fn create_key(&self, name: &str) -> Result<NewKey, Error> {
        self.create_key_expiring(name, None).await
    }

    /// Create an access key for `name` with an optional expiry time (Unix ms);
    /// the secret is returned once.
    pub async fn create_key_expiring(
        &self,
        name: &str,
        expires_ms: Option<i64>,
    ) -> Result<NewKey, Error> {
        let k = NewKey {
            access_key_id: new_key_id(),
            secret: new_secret(),
            expires_ms,
        };
        self.add_key(name, &k.access_key_id, &k.secret, expires_ms)
            .await?;
        Ok(k)
    }

    /// Revoke an access key.
    pub async fn delete_key(&self, name: &str, id: &str) -> Result<(), Error> {
        validate_key_id(id)?;
        let p = self.get(name).await?;
        if !p.keys.iter().any(|k| k.id == id) {
            return Err(Error::NotFound(format!("access key {id}")));
        }
        self.update(name, |p| {
            p.keys.retain(|k| k.id != id);
            Ok(())
        })
        .await?;
        self.store.delete(&Self::key_index(id)).await?;
        if let Err(e) = self.store.delete(&Self::key_usage(id)).await {
            tracing::warn!(
                principal = name,
                key = id,
                "failed to delete key usage: {e}"
            );
        }
        Ok(())
    }

    /// The principal owning `id` if `secret` matches and the key has not
    /// expired. Argon2 runs on a blocking thread, a few at a time (at most one
    /// per CPU).
    pub async fn verify(&self, id: &str, secret: &str) -> Result<Option<ServicePrincipal>, Error> {
        Ok(self.verify_key(id, secret).await?.map(|v| v.principal))
    }

    /// Like [`Self::verify`], returning the matched key metadata as well.
    pub async fn verify_key(&self, id: &str, secret: &str) -> Result<Option<VerifiedKey>, Error> {
        self.verify_key_at(id, secret, now_ms()).await
    }

    /// Like [`Self::verify_key`], checking expiry against `now_ms`.
    pub async fn verify_key_at(
        &self,
        id: &str,
        secret: &str,
        now_ms: i64,
    ) -> Result<Option<VerifiedKey>, Error> {
        if validate_key_id(id).is_err() {
            return Ok(None);
        }
        let Some((b, _)) = self.store.get(&Self::key_index(id)).await? else {
            return Ok(None);
        };
        let index: KeyIndex = serde_json::from_slice(&b).map_err(|e| corrupt(id, e))?;
        let Some((p, _)) = self.read(&index.principal).await? else {
            return Ok(None);
        };
        let Some(key) = p.keys.iter().find(|k| k.id == id) else {
            return Ok(None);
        };
        // Reject expired keys before Argon2 so expired clients cannot burn CPU slots.
        if key.is_expired_at(now_ms) {
            tracing::debug!(
                principal = %p.name,
                key = id,
                expires_ms = ?key.expires_ms,
                "access key expired"
            );
            return Ok(None);
        }
        let hash = key.secret_hash.clone();
        let expires_ms = key.expires_ms;
        let secret = secret.to_owned();
        let ok = argon2(move || verify_secret(&secret, &hash)).await?;
        Ok(ok.then_some(VerifiedKey {
            principal: p,
            key_id: id.to_owned(),
            expires_ms,
        }))
    }

    /// Make sure an admin principal `name` exists with key `id`/`secret`
    /// (from configuration). Rotating the secret in configuration rotates it here.
    ///
    /// Idempotent and safe when several replicas start at once: each one
    /// converges on the same state instead of failing when a peer wins a race.
    pub async fn bootstrap_admin(&self, name: &str, id: &str, secret: &str) -> Result<(), Error> {
        validate_key_id(id)?;
        if secret.len() < 16 {
            return Err(Error::Invalid {
                what: "bootstrap secret (at least 16 characters)".into(),
                value: "<redacted>".into(),
            });
        }
        let untrusted = match self.create(name, true).await {
            Ok(_) => false,
            Err(Error::AlreadyExists(_)) => self.read(name).await?.is_none(),
            Err(e) => return Err(e),
        };
        if untrusted {
            // A record exists but is ignored (no valid MAC). The bootstrap
            // admin comes from configuration, so it may replace it; the old
            // record's keys are not carried over.
            tracing::warn!(
                principal = name,
                "replacing an untrusted record for the bootstrap admin"
            );
            let fresh = ServicePrincipal {
                name: name.to_owned(),
                admin: true,
                created_ms: now_ms(),
                keys: vec![],
                mac: None,
            };
            self.store
                .put(&Self::principal_key(name), self.encode(&fresh))
                .await?;
            // Our key's index entry may predate the replacement; re-added below.
            self.store.delete(&Self::key_index(id)).await?;
        }
        self.update(name, |p| {
            p.admin = true;
            Ok(())
        })
        .await?;
        for attempt in 0..50u32 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(
                    20 * u64::from(attempt.min(10)),
                ))
                .await;
            }
            if self
                .verify(id, secret)
                .await?
                .is_some_and(|p| p.name == name)
            {
                return Ok(());
            }
            let p = self.get(name).await?;
            if p.keys.iter().any(|k| k.id == id) {
                // Our key with another secret: rotation. Replace it (a peer may race; loop).
                match self.delete_key(name, id).await {
                    Ok(()) | Err(Error::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
                continue;
            }
            match self.store.get(&Self::key_index(id)).await? {
                Some((b, _)) => {
                    let index: KeyIndex = serde_json::from_slice(&b).map_err(|e| corrupt(id, e))?;
                    if index.principal != name {
                        return Err(Error::AlreadyExists(format!(
                            "access key {id} belongs to another principal"
                        )));
                    }
                    // A peer is between writing the index and the principal:
                    // wait. If that takes too long, the entry is stale (a peer
                    // replaced the record after adding it): drop it, re-add.
                    if attempt > 10 {
                        self.store.delete(&Self::key_index(id)).await?;
                    }
                }
                None => match self.add_key(name, id, secret, None).await {
                    Ok(()) | Err(Error::AlreadyExists(_)) => {} // a peer won; verify next round
                    Err(e) => return Err(e),
                },
            }
        }
        Err(Error::ConcurrentUpdate(format!(
            "bootstrap of principal {name}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;

    /// A gauge that keeps its value, in thousandths.
    #[derive(Default)]
    struct Counter(AtomicI64);

    impl metrics::GaugeFn for Counter {
        #[allow(clippy::cast_possible_truncation)]
        fn increment(&self, v: f64) {
            self.0.fetch_add((v * 1000.0) as i64, Ordering::SeqCst);
        }
        #[allow(clippy::cast_possible_truncation)]
        fn decrement(&self, v: f64) {
            self.0.fetch_sub((v * 1000.0) as i64, Ordering::SeqCst);
        }
        #[allow(clippy::cast_possible_truncation)]
        fn set(&self, v: f64) {
            self.0.store((v * 1000.0) as i64, Ordering::SeqCst);
        }
    }

    /// RC-10: a request cancelled while it waits for an Argon2 slot used to
    /// leave `ledge_auth_verifications_waiting` one too high for good.
    #[tokio::test]
    async fn a_cancelled_wait_is_uncounted() {
        let counter = Arc::new(Counter::default());
        let slots = Arc::new(tokio::sync::Semaphore::new(0)); // every slot busy
        let task = {
            let (slots, gauge) = (slots.clone(), metrics::Gauge::from_arc(counter.clone()));
            tokio::spawn(async move { acquire_counted(&slots, gauge).await.map(|_| ()) })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(counter.0.load(Ordering::SeqCst), 1000, "waiting");
        task.abort(); // the client went away
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(counter.0.load(Ordering::SeqCst), 0, "uncounted");

        // and a wait that gets its permit is uncounted too
        slots.add_permits(1);
        let permit = acquire_counted(&slots, metrics::Gauge::from_arc(counter.clone()))
            .await
            .unwrap();
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);
        drop(permit);
    }
}
