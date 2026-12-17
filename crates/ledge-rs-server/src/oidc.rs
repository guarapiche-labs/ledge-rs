//! OIDC bearer-token validation (discovery + JWKS).
//!
//! For each configured issuer: `<issuer>/.well-known/openid-configuration`
//! gives `jwks_uri`; keys are cached and re-fetched when a token names an
//! unknown `kid` (at most every 30 s per issuer). Tokens must be signed with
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
}

#[derive(Default)]
struct IssuerKeys {
    keys: HashMap<String, (DecodingKey, Option<Algorithm>)>,
    fetched: Option<Instant>,
}

/// Validates bearer tokens.
pub struct Oidc {
    cfg: OidcConfig,
    http: reqwest::Client,
    keys: RwLock<HashMap<String, IssuerKeys>>,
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
    /// # Panics
    /// If the HTTP client cannot be built (TLS backend unavailable).
    #[must_use]
    pub fn new(cfg: OidcConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("http client");
        Self {
            cfg,
            http,
            keys: RwLock::default(),
        }
    }

    /// Fetch discovery documents and key sets of all issuers (readiness).
    pub async fn warm_up(&self) -> Result<(), String> {
        for iss in &self.cfg.issuers {
            self.refresh(iss).await?;
        }
        Ok(())
    }

    async fn refresh(&self, issuer: &str) -> Result<(), String> {
        let url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let d: Discovery = self
            .http
            .get(&url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("{url}: {e}"))?
            .json()
            .await
            .map_err(|e| format!("{url}: {e}"))?;
        let set: JwkSet = self
            .http
            .get(&d.jwks_uri)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("{}: {e}", d.jwks_uri))?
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
        let mut all = self.keys.write().await;
        let entry = all.entry(issuer.to_owned()).or_default();
        entry.keys = keys;
        entry.fetched = Some(Instant::now());
        Ok(())
    }

    async fn key(&self, issuer: &str, kid: &str) -> Option<(DecodingKey, Option<Algorithm>)> {
        if let Some(k) = self
            .keys
            .read()
            .await
            .get(issuer)
            .and_then(|i| i.keys.get(kid))
            .cloned()
        {
            return Some(k);
        }
        let recently = self
            .keys
            .read()
            .await
            .get(issuer)
            .and_then(|i| i.fetched)
            .is_some_and(|t| t.elapsed() < REFETCH_MIN_INTERVAL);
        if recently {
            return None; // don't let unknown kids hammer the IdP
        }
        if let Err(e) = self.refresh(issuer).await {
            tracing::warn!(issuer, "fetching OIDC keys failed: {e}");
            return None;
        }
        self.keys
            .read()
            .await
            .get(issuer)
            .and_then(|i| i.keys.get(kid))
            .cloned()
    }

    /// Validate `token`; returns the principal name.
    pub async fn validate(&self, token: &str) -> Result<String, String> {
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
        let (key, key_alg) = self
            .key(iss, &kid)
            .await
            .ok_or_else(|| format!("unknown signing key {kid} for {iss}"))?;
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
        Ok(name.to_owned())
    }
}
