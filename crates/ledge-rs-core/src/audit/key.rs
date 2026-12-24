//! Audit keys: keyed BLAKE3 MACs over batches and the stream manifest.

use std::fmt;

use crate::error::{Error, Result};

use super::{KEY_CONTEXT, MIN_AUDIT_SECRET_LEN};

/// Keyed BLAKE3 credentials for sealing and verifying audit batches and
/// `_ledge/audit/streams.json` (derived from `LEDGE_INTEGRITY_KEY`).
#[derive(Clone)]
pub struct AuditKey {
    current: [u8; 32],
    previous: Option<[u8; 32]>,
}

impl fmt::Debug for AuditKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuditKey")
            .field("previous", &self.previous.is_some())
            .finish_non_exhaustive()
    }
}

impl AuditKey {
    /// Derive audit MAC keys from `secret` (and optional `previous` during rotation).
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] if a secret is shorter than [`MIN_AUDIT_SECRET_LEN`].
    pub fn new(secret: &str, previous: Option<&str>) -> Result<Self> {
        let derive = |s: &str, name: &'static str| {
            if s.len() < MIN_AUDIT_SECRET_LEN {
                return Err(Error::Invalid {
                    what: name.into(),
                    value: format!("must be at least {MIN_AUDIT_SECRET_LEN} characters"),
                });
            }
            Ok(blake3::derive_key(KEY_CONTEXT, s.as_bytes()))
        };
        Ok(Self {
            current: derive(secret, "LEDGE_INTEGRITY_KEY")?,
            previous: previous
                .map(|p| derive(p, "LEDGE_INTEGRITY_KEY_PREVIOUS"))
                .transpose()?,
        })
    }

    fn mac_with(key: &[u8; 32], location: &str, body: &[u8]) -> blake3::Hash {
        let mut h = blake3::Hasher::new_keyed(key);
        h.update(location.as_bytes());
        h.update(b"\n");
        h.update(body);
        h.finalize()
    }

    /// Seal `body` bound to relative storage `location` using the current key.
    #[must_use]
    pub fn seal(&self, location: &str, body: &[u8]) -> String {
        Self::mac_with(&self.current, location, body)
            .to_hex()
            .to_string()
    }

    /// Constant-time check of `mac` against `current` (or `previous`).
    #[must_use]
    pub fn verify(&self, location: &str, body: &[u8], mac: Option<&str>) -> bool {
        let Some(Ok(expected)) = mac.map(blake3::Hash::from_hex) else {
            return false;
        };
        expected == Self::mac_with(&self.current, location, body)
            || self
                .previous
                .as_ref()
                .is_some_and(|k| expected == Self::mac_with(k, location, body))
    }
}
