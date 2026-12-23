//! OIDC bearer-token validation (discovery + JWKS).
//!
//! For each configured issuer: `<issuer>/.well-known/openid-configuration`
//! gives `jwks_uri`; keys are cached and re-fetched when a token names an
//! unknown `kid`: at most once every 30 s per issuer, successful or not, and by
//! one task at a time, so a burst of tokens with an unknown `kid` (key rotation,
//! or forged tokens) causes one fetch, not one per request (#188). Tokens must be signed with
//! an asymmetric algorithm (RSA, RSA-PSS, ECDSA or EdDSA) by a key of a
//! configured issuer, carry that `iss`, the configured `aud`, and be
//! within `exp`/`nbf` (60 s leeway).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::RwLock;

const REFETCH_MIN_INTERVAL: Duration = Duration::from_secs(30);

/// Configuration of the OIDC validator.
#[derive(Clone, Debug)]
pub struct OidcConfig {
    /// Trusted issuer URLs (exactly as in the tokens' `iss`).
    pub issuers: Vec<String>,
    /// Required `aud`.
    pub audience: String,
    /// Claim used as principal name (falls back to `sub`).
    pub name_claim: String,
    /// Claim holding the caller's groups (a list of strings, or one string);
    /// empty: groups are not read.
    pub groups_claim: String,
    /// Extra trusted CA certificates (PEM bundle) for discovery and JWKS,
    /// e.g. the cluster CA when the issuer is the Kubernetes API server.
    pub ca_pem: Option<String>,
    /// A bearer token sent with discovery and JWKS requests, read from this
    /// file on every fetch (rotated service-account tokens). Kubernetes only
    /// serves issuer discovery to authenticated callers.
    pub discovery_token_file: Option<std::path::PathBuf>,
}

/// What a valid token says about the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OidcIdentity {
    /// Principal name (the name claim, else `sub`).
    pub name: String,
    /// Groups from the groups claim (see [`OidcConfig::groups_claim`]).
    pub groups: Vec<String>,
}

/// Groups beyond this many, or longer than this, are ignored.
const MAX_GROUPS: usize = 1000;
const MAX_GROUP_LEN: usize = 256;

/// Groups from a claim value: a list of strings or a single string.
fn groups_from(v: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = match v {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    };
    out.retain(|g| !g.is_empty() && g.len() <= MAX_GROUP_LEN);
    out.truncate(MAX_GROUPS);
    out.sort();
    out.dedup();
    out
}

#[derive(Default)]
struct IssuerKeys {
    keys: HashMap<String, (DecodingKey, Option<Algorithm>)>,
    /// Last refresh attempt, successful or not.
    attempted: Option<Instant>,
}

/// Validates bearer tokens.
pub struct Oidc {
    cfg: OidcConfig,
    http: reqwest::Client,
    keys: RwLock<HashMap<String, IssuerKeys>>,
    /// One refresh at a time per issuer (single-flight). Built from the
    /// configured issuers, so the map itself never changes.
    refreshing: HashMap<String, tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for Oidc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Oidc")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct Discovery {
    jwks_uri: String,
}

fn asymmetric(alg: Algorithm) -> bool {
    !matches!(alg, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512)
}

impl Oidc {
    /// A validator for `cfg`.
    ///
    /// # Errors
    /// If `ca_pem` holds no valid certificate, or the HTTP client can't be built.
    pub fn new(cfg: OidcConfig) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(10));
        if let Some(pem) = &cfg.ca_pem {
            let certs = reqwest::Certificate::from_pem_bundle(pem.as_bytes())
                .map_err(|e| format!("OIDC CA bundle: {e}"))?;
            if certs.is_empty() {
                return Err("OIDC CA bundle: no certificate found".into());
            }
            for c in certs {
                builder = builder.add_root_certificate(c);
            }
        }
        let http = builder.build().map_err(|e| format!("http client: {e}"))?;
        let refreshing = cfg
            .issuers
            .iter()
            .map(|i| (i.clone(), tokio::sync::Mutex::new(())))
            .collect();
        Ok(Self {
            cfg,
            http,
            keys: RwLock::default(),
            refreshing,
        })
    }

    /// `GET url`, with the discovery token if one is configured.
    async fn fetch(&self, url: &str) -> Result<reqwest::Response, String> {
        let mut req = self.http.get(url);
        if let Some(path) = &self.cfg.discovery_token_file {
            let token = tokio::fs::read_to_string(path)
                .await
                .map_err(|e| format!("OIDC discovery token {}: {e}", path.display()))?;
            req = req.bearer_auth(token.trim());
        }
        req.send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("{url}: {e}"))
    }

    /// Fetch discovery documents and key sets of all issuers (readiness).
    ///
    /// A failure here is not recorded as a refresh attempt, so the first token
    /// that needs the keys still triggers one fetch.
    pub async fn warm_up(&self) -> Result<(), String> {
        for iss in &self.cfg.issuers {
            let keys = self.fetch_keys(iss).await?;
            let mut all = self.keys.write().await;
            let entry = all.entry(iss.clone()).or_default();
            entry.keys = keys;
            entry.attempted = Some(Instant::now());
        }
        Ok(())
    }

    /// Fetch `issuer`'s keys, recording the attempt whether or not it succeeds.
    async fn refresh(&self, issuer: &str) -> Result<(), String> {
        let fetched = self.fetch_keys(issuer).await;
        let mut all = self.keys.write().await;
        let entry = all.entry(issuer.to_owned()).or_default();
        entry.attempted = Some(Instant::now());
        entry.keys = fetched?;
        Ok(())
    }

    async fn fetch_keys(
        &self,
        issuer: &str,
    ) -> Result<HashMap<String, (DecodingKey, Option<Algorithm>)>, String> {
        let url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let d: Discovery = self
            .fetch(&url)
            .await?
            .json()
            .await
            .map_err(|e| format!("{url}: {e}"))?;
        let set: JwkSet = self
            .fetch(&d.jwks_uri)
            .await?
            .json()
            .await
            .map_err(|e| format!("{}: {e}", d.jwks_uri))?;
        let mut keys = HashMap::new();
        for jwk in &set.keys {
            let (Some(kid), Ok(key)) = (jwk.common.key_id.clone(), DecodingKey::from_jwk(jwk))
            else {
                continue; // keys without kid or of unsupported types are skipped
            };
            let alg = jwk
                .common
                .key_algorithm
                .and_then(|a| a.to_string().parse::<Algorithm>().ok());
            keys.insert(kid, (key, alg));
        }
        Ok(keys)
    }

    async fn cached(&self, issuer: &str, kid: &str) -> Option<(DecodingKey, Option<Algorithm>)> {
        self.keys
            .read()
            .await
            .get(issuer)
            .and_then(|i| i.keys.get(kid))
            .cloned()
    }

    async fn key(&self, issuer: &str, kid: &str) -> Option<(DecodingKey, Option<Algorithm>)> {
        if let Some(k) = self.cached(issuer, kid).await {
            return Some(k);
        }
        // Single-flight: concurrent requests for an unknown kid wait here, and
        // all but the first find either the key or a recent attempt.
        let _refreshing = self.refreshing.get(issuer)?.lock().await;
        if let Some(k) = self.cached(issuer, kid).await {
            return Some(k);
        }
        let recently = self
            .keys
            .read()
            .await
            .get(issuer)
            .and_then(|i| i.attempted)
            .is_some_and(|t| t.elapsed() < REFETCH_MIN_INTERVAL);
        if recently {
            return None; // don't let unknown kids, or a failing IdP, cause refetches
        }
        if let Err(e) = self.refresh(issuer).await {
            tracing::warn!(issuer, "fetching OIDC keys failed: {e}");
            return None;
        }
        self.cached(issuer, kid).await
    }

    /// Validate `token`; returns the principal name and groups.
    pub async fn validate(&self, token: &str) -> Result<OidcIdentity, String> {
        self.validate_with(token, true)
            .await?
            .ok_or_else(|| "unknown signing key".into())
    }

    /// Like [`Oidc::validate`], but only with keys already fetched: never
    /// a request to the issuer. `Ok(None)` if the token's key isn't known
    /// yet, so checking it would need a fetch (#283).
    pub async fn validate_cached(&self, token: &str) -> Result<Option<OidcIdentity>, String> {
        self.validate_with(token, false).await
    }

    async fn validate_with(
        &self,
        token: &str,
        fetch: bool,
    ) -> Result<Option<OidcIdentity>, String> {
        let header =
            jsonwebtoken::decode_header(token).map_err(|e| format!("malformed token: {e}"))?;
        if !asymmetric(header.alg) {
            return Err(format!("algorithm {:?} not accepted", header.alg));
        }
        let kid = header.kid.ok_or("token has no kid")?;
        let unverified: Value = jsonwebtoken::dangerous::insecure_decode_claims(token)
            .map_err(|e| format!("malformed claims: {e}"))?;
        let iss = unverified
            .get("iss")
            .and_then(Value::as_str)
            .ok_or("token has no iss")?;
        if !self.cfg.issuers.iter().any(|i| i == iss) {
            return Err(format!("issuer {iss} is not trusted"));
        }
        let key = if fetch {
            self.key(iss, &kid).await
        } else {
            self.cached(iss, &kid).await
        };
        let Some((key, key_alg)) = key else {
            return if fetch {
                Err(format!("unknown signing key {kid} for {iss}"))
            } else {
                Ok(None)
            };
        };
        if key_alg.is_some_and(|a| a != header.alg) {
            return Err("token algorithm does not match its key".into());
        }
        let mut v = Validation::new(header.alg);
        v.set_audience(&[&self.cfg.audience]);
        v.set_issuer(&[iss]);
        v.leeway = 60;
        v.validate_nbf = true;
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        let data = jsonwebtoken::decode::<Value>(token, &key, &v)
            .map_err(|e| format!("invalid token: {e}"))?;
        let name = data
            .claims
            .get(&self.cfg.name_claim)
            .and_then(Value::as_str)
            .or_else(|| data.claims.get("sub").and_then(Value::as_str))
            .ok_or("token has no usable name claim")?;
        let groups = if self.cfg.groups_claim.is_empty() {
            Vec::new()
        } else {
            groups_from(data.claims.get(&self.cfg.groups_claim))
        };
        Ok(Some(OidcIdentity {
            name: name.to_owned(),
            groups,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn groups_claim_shapes() {
        assert_eq!(
            groups_from(Some(&json!(["b", "a", "b", 7, ""]))),
            ["a", "b"]
        );
        assert_eq!(groups_from(Some(&json!("solo"))), ["solo"]);
        let none: Vec<String> = Vec::new();
        assert_eq!(groups_from(Some(&json!({"no": "map"}))), none);
        assert_eq!(groups_from(None), none);
        let many: Vec<String> = (0..2000).map(|i| format!("g{i:04}")).collect();
        assert_eq!(groups_from(Some(&json!(many))).len(), MAX_GROUPS);
        assert_eq!(groups_from(Some(&json!(["x".repeat(300)]))), none);
    }
}
