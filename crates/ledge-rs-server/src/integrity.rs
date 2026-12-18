//! Integrity of ledge-server's own records (design 0004, layer 4).
//!
//! Service principals and role bindings live in the bucket, so anyone who
//! can write it could plant an admin principal or a binding. With an
//! integrity key, each record carries a MAC: BLAKE3 keyed by a secret that
//! is never stored in the bucket, over the record's storage key and its
//! canonical JSON (without the MAC). Records with a missing or wrong MAC are
//! ignored, so writes that bypass ledge-server have no effect.
//!
//! Binding the MAC to the storage key stops a valid record from being
//! copied elsewhere (another principal's file, another deployment's prefix).

use serde::Serialize;

const CONTEXT: &str = "ledge-server record integrity v1";

/// The verdict on one record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seal {
    /// MAC'd with the current key.
    Current,
    /// MAC'd with the previous key (accepted; resealed at startup).
    Previous,
    /// No MAC (written before integrity was on, or straight into storage).
    Unsealed,
    /// A MAC that matches no key: tampered, or a key that isn't configured.
    Invalid,
}

impl Seal {
    /// Accepted as genuine.
    #[must_use]
    pub fn trusted(self) -> bool {
        matches!(self, Self::Current | Self::Previous)
    }
}

/// Integrity keys (from configuration, never from storage).
pub struct Integrity {
    current: [u8; 32],
    previous: Option<[u8; 32]>,
}

impl std::fmt::Debug for Integrity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Integrity")
            .field("previous", &self.previous.is_some())
            .finish_non_exhaustive()
    }
}

/// Minimum secret length, so the key can't be guessed.
pub const MIN_SECRET_LEN: usize = 32;

impl Integrity {
    /// Keys derived from secrets of at least [`MIN_SECRET_LEN`] characters.
    ///
    /// # Errors
    /// If a secret is too short.
    pub fn new(secret: &str, previous: Option<&str>) -> Result<Self, String> {
        let derive = |s: &str, what: &str| {
            if s.len() < MIN_SECRET_LEN {
                return Err(format!(
                    "{what} must be at least {MIN_SECRET_LEN} characters"
                ));
            }
            Ok(blake3::derive_key(CONTEXT, s.as_bytes()))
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

    /// The MAC of `body` stored at `location`, with the current key.
    #[must_use]
    pub fn seal(&self, location: &str, body: &[u8]) -> String {
        Self::mac_with(&self.current, location, body)
            .to_hex()
            .to_string()
    }

    /// Judge `mac` for `body` at `location`.
    #[must_use]
    pub fn check(&self, location: &str, body: &[u8], mac: Option<&str>) -> Seal {
        let Some(mac) = mac else {
            return Seal::Unsealed;
        };
        // blake3::Hash compares in constant time.
        let Ok(mac) = blake3::Hash::from_hex(mac) else {
            return Seal::Invalid;
        };
        let matches = |key: &[u8; 32]| mac == Self::mac_with(key, location, body);
        if matches(&self.current) {
            Seal::Current
        } else if self.previous.as_ref().is_some_and(matches) {
            Seal::Previous
        } else {
            Seal::Invalid
        }
    }
}

/// A record that can carry a MAC.
pub trait Sealed: Serialize + Clone {
    /// The MAC field.
    fn mac_mut(&mut self) -> &mut Option<String>;

    /// Canonical bytes: the record without its MAC.
    fn body(&self) -> Vec<u8> {
        let mut unsealed = self.clone();
        *unsealed.mac_mut() = None;
        serde_json::to_vec(&unsealed).expect("serializable")
    }
}

/// Bytes to store for `record` at `location`: sealed if `integrity` is on.
///
/// # Panics
/// Never: records are plain data that always serialize.
pub fn encode<T: Sealed>(
    integrity: Option<&Integrity>,
    location: &str,
    record: &T,
) -> bytes::Bytes {
    let mut r = record.clone();
    *r.mac_mut() = integrity.map(|i| i.seal(location, &r.body()));
    bytes::Bytes::from(serde_json::to_vec(&r).expect("serializable"))
}

/// The verdict on a decoded `record` read from `location`; `None` when
/// integrity is off (everything is accepted).
pub fn check<T: Sealed>(integrity: Option<&Integrity>, location: &str, record: &T) -> Option<Seal> {
    let i = integrity?;
    let mac = record.clone().mac_mut().clone();
    Some(i.check(location, &record.body(), mac.as_deref()))
}

/// Log and count a record that is ignored.
pub fn rejected(kind: &'static str, location: &str, seal: Seal) {
    tracing::warn!(
        kind,
        location,
        seal = ?seal,
        "ignoring a record without a valid integrity MAC (written outside ledge-server?)"
    );
    metrics::counter!("ledge_integrity_rejected_total", "kind" => kind).increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seals_and_verdicts() {
        let old = Integrity::new(&"o".repeat(32), None).unwrap();
        let i = Integrity::new(&"k".repeat(32), Some(&"o".repeat(32))).unwrap();
        let mac = i.seal("principals/a.json", b"{}");
        assert_eq!(
            i.check("principals/a.json", b"{}", Some(&mac)),
            Seal::Current
        );
        assert_eq!(
            i.check("principals/b.json", b"{}", Some(&mac)),
            Seal::Invalid,
            "moved"
        );
        assert_eq!(
            i.check("principals/a.json", b"{ }", Some(&mac)),
            Seal::Invalid,
            "changed"
        );
        assert_eq!(i.check("principals/a.json", b"{}", None), Seal::Unsealed);
        assert_eq!(
            i.check("principals/a.json", b"{}", Some("zz")),
            Seal::Invalid
        );
        let by_old = old.seal("principals/a.json", b"{}");
        assert_eq!(
            i.check("principals/a.json", b"{}", Some(&by_old)),
            Seal::Previous
        );
        assert!(Integrity::new("short", None).is_err());
        assert!(!format!("{i:?}").contains('k'));
    }
}
