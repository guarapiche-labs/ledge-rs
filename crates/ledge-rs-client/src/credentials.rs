//! How the client authenticates: fixed credentials, or a token file re-read as it rotates.

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine;
use ledge_rs_core::{Error, Result};

/// How the client authenticates.
#[derive(Clone, Debug, Default)]
pub enum Credentials {
    /// No `Authorization` header (servers with `--auth none`).
    #[default]
    None,
    /// An OIDC bearer token.
    Bearer(String),
    /// A file holding a bearer token. It is read at most once a minute, and
    /// again when the server answers `401`, so a token rotated in place (a
    /// Kubernetes projected service-account token) is picked up without an
    /// error (#220).
    BearerFile(PathBuf),
    /// A service principal's access key.
    AccessKey {
        /// Public key id.
        access_key_id: String,
        /// Secret.
        secret: String,
    },
}

impl Credentials {
    /// From the environment: `LEDGE_TOKEN`, else `LEDGE_TOKEN_FILE`, else
    /// `LEDGE_ACCESS_KEY_ID` + `LEDGE_SECRET_ACCESS_KEY`, else none.
    #[must_use]
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(t) = var("LEDGE_TOKEN") {
            Self::Bearer(t)
        } else if let Some(f) = var("LEDGE_TOKEN_FILE") {
            Self::BearerFile(f.into())
        } else if let (Some(id), Some(secret)) =
            (var("LEDGE_ACCESS_KEY_ID"), var("LEDGE_SECRET_ACCESS_KEY"))
        {
            Self::AccessKey {
                access_key_id: id,
                secret,
            }
        } else {
            Self::None
        }
    }

    /// The `Authorization` header of credentials that don't come from a file
    /// (a file's token is read by [`TokenFile`]).
    pub(crate) fn fixed_header(&self) -> Option<String> {
        match self {
            Self::None | Self::BearerFile(_) => None,
            Self::Bearer(t) => Some(format!("Bearer {t}")),
            Self::AccessKey {
                access_key_id,
                secret,
            } => Some(format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD
                    .encode(format!("{access_key_id}:{secret}"))
            )),
        }
    }
}

/// How long a token read from a file is used before the file is read again
/// (#220). Projected service-account tokens rotate about hourly; a rotation
/// inside this window is caught by the `401` it causes.
pub(crate) const TOKEN_FILE_TTL: Duration = Duration::from_secs(60);

/// The header for [`Credentials::BearerFile`], read with `tokio::fs` and
/// cached for a TTL. Clones of a [`Client`] share it.
#[derive(Debug)]
pub(crate) struct TokenFile {
    ttl: Duration,
    cached: tokio::sync::Mutex<Option<(String, std::time::Instant)>>,
}

impl TokenFile {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            cached: tokio::sync::Mutex::new(None),
        }
    }

    /// The header from `path`: the cached one within the TTL, unless
    /// `reread`. One task reads at a time; the others then use its result.
    pub(crate) async fn header(&self, path: &std::path::Path, reread: bool) -> Result<String> {
        let mut cached = self.cached.lock().await;
        if !reread
            && let Some((h, at)) = &*cached
            && at.elapsed() < self.ttl
        {
            return Ok(h.clone());
        }
        let t = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| Error::Unauthenticated(format!("{}: {e}", path.display())))?;
        let h = format!("Bearer {}", t.trim());
        *cached = Some((h.clone(), std::time::Instant::now()));
        Ok(h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    pub(crate) async fn a_token_file_is_cached_for_its_ttl() {
        let dir = std::env::temp_dir().join(format!("ledge-token-ttl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token");
        let cache = TokenFile::new(Duration::from_millis(200));
        std::fs::write(&file, "a\n").unwrap();
        assert_eq!(cache.header(&file, false).await.unwrap(), "Bearer a");
        std::fs::write(&file, "b").unwrap();
        assert_eq!(cache.header(&file, false).await.unwrap(), "Bearer a");
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(cache.header(&file, false).await.unwrap(), "Bearer b");
        std::fs::write(&file, "c").unwrap();
        assert_eq!(cache.header(&file, true).await.unwrap(), "Bearer c");
        assert_eq!(cache.header(&file, false).await.unwrap(), "Bearer c");
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(
            cache.header(&file, true).await,
            Err(Error::Unauthenticated(_))
        ));
    }
}
