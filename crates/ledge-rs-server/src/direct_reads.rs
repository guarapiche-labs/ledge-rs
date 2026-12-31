//! Configuration, signing, and plain-URI resolution for direct reads
//! (design 0028, #42).
//!
//! Clients call `POST /api/v1/repos/{repo}/refs/{ref}/locations` to obtain
//! short-lived presigned `GET` URLs (or opt-in plain `s3://` / `az://` URIs
//! when `allow_plain` is enabled) for immutable data objects under
//! `<repo-prefix>/data/<xx>/<id>`.
//!
//! Signed URLs are bearer credentials: never log them or place them in error
//! messages.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use object_store::path::Path;
use object_store::signer::{Method, Signer};

use crate::error::{ApiError, ApiResult};

/// Default lifetime of presigned read URLs (design 0028, decision 3).
pub const DEFAULT_TTL_MINUTES: u64 = 15;
/// Minimum allowed lifetime of presigned read URLs.
pub const MIN_TTL_MINUTES: u64 = 1;
/// Maximum allowed lifetime of presigned read URLs.
pub const MAX_TTL_MINUTES: u64 = 60;
/// Maximum paths accepted in one `POST .../locations` request.
pub const MAX_PATHS_PER_REQUEST: usize = 1000;

/// Server-side direct-read settings and backend signer handle.
#[derive(Clone, Debug)]
pub struct DirectReads {
    /// Whether presigned direct reads are enabled (`LEDGE_DIRECT_READS`).
    pub enabled: bool,
    /// Lifetime of issued presigned `GET` URLs (`LEDGE_DIRECT_READS_TTL`).
    pub ttl: Duration,
    /// Whether callers may opt in to plain bucket URIs (`LEDGE_DIRECT_READS_ALLOW_PLAIN`).
    ///
    /// Off by default: plain URIs let clients read directly with their own
    /// bucket credentials, bypassing ledge authorization and audit logging.
    pub allow_plain: bool,
    /// Object-store URL signer (present on S3 and Azure backends).
    pub signer: Option<Arc<dyn Signer>>,
    /// Base bucket/container URI for plain reads (e.g. `s3://bucket`, `az://container`).
    pub plain_base: Option<String>,
}

impl Default for DirectReads {
    fn default() -> Self {
        Self {
            enabled: true,
            ttl: Duration::from_secs(DEFAULT_TTL_MINUTES * 60),
            allow_plain: false,
            signer: None,
            plain_base: None,
        }
    }
}

fn unavailable(reason: &'static str, detail: &'static str) -> ApiError {
    metrics::counter!("ledge_direct_reads_unavailable_total", "reason" => reason).increment(1);
    ApiError::new(StatusCode::CONFLICT, "direct-reads-unavailable", detail)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl DirectReads {
    /// Validate that the requested mode (presigned vs plain) is enabled and
    /// supported by the configured object store before resolving entries.
    ///
    /// # Errors
    /// Returns `409 direct-reads-unavailable` and increments
    /// `ledge_direct_reads_unavailable_total{reason}` when unavailable.
    pub fn check_mode(&self, plain: bool) -> ApiResult<()> {
        if plain {
            if !self.allow_plain {
                return Err(unavailable(
                    "plain-disabled",
                    "plain bucket addresses are disabled on this server",
                ));
            }
            if self.plain_base.is_none() {
                return Err(unavailable(
                    "unsupported-store",
                    "this storage backend does not have a bucket URI for direct reads",
                ));
            }
            return Ok(());
        }
        if !self.enabled {
            return Err(unavailable(
                "disabled",
                "direct reads are disabled on this server",
            ));
        }
        if self.signer.is_none() {
            return Err(unavailable(
                "unsupported-store",
                "this storage backend cannot sign direct-read URLs",
            ));
        }
        Ok(())
    }

    /// Resolve `paths` to presigned `GET` URLs (with `expires_at = Some(ms)`)
    /// or plain bucket URIs (with `expires_at = None`).
    ///
    /// # Errors
    /// Returns `409 direct-reads-unavailable` if disabled, unsupported, or
    /// signing fails. Never includes signed URLs or signatures in errors/logs.
    pub async fn locate(
        &self,
        paths: &[Path],
        plain: bool,
    ) -> ApiResult<(Option<i64>, Vec<String>)> {
        self.check_mode(plain)?;
        if paths.is_empty() {
            let expires = (!plain).then(|| {
                let ttl_ms = i64::try_from(self.ttl.as_millis()).unwrap_or(i64::MAX);
                now_ms().saturating_add(ttl_ms)
            });
            return Ok((expires, Vec::new()));
        }
        if plain {
            let base = self
                .plain_base
                .as_deref()
                .ok_or_else(|| {
                    unavailable(
                        "unsupported-store",
                        "this storage backend does not have a bucket URI for direct reads",
                    )
                })?
                .trim_end_matches('/');
            let urls = paths
                .iter()
                .map(|p| format!("{base}/{}", p.as_ref()))
                .collect();
            return Ok((None, urls));
        }
        let signer = self.signer.as_ref().ok_or_else(|| {
            unavailable(
                "unsupported-store",
                "this storage backend cannot sign direct-read URLs",
            )
        })?;
        let ttl_ms = i64::try_from(self.ttl.as_millis()).unwrap_or(i64::MAX);
        let expires_at = now_ms().saturating_add(ttl_ms);
        let urls = signer
            .signed_urls(Method::GET, paths, self.ttl)
            .await
            .map_err(|_| {
                // Do not include backend error text here in case it echoes a URL or signature.
                tracing::warn!("direct-read URL signing failed");
                unavailable(
                    "signing-failed",
                    "failed to sign direct-read URLs for this storage backend",
                )
            })?;
        if urls.len() != paths.len() {
            tracing::warn!(
                expected = paths.len(),
                got = urls.len(),
                "direct-read signer returned unexpected URL count"
            );
            return Err(unavailable(
                "signing-failed",
                "failed to sign direct-read URLs for this storage backend",
            ));
        }
        Ok((Some(expires_at), urls.into_iter().map(Into::into).collect()))
    }
}
