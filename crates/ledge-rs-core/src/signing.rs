//! Signed commits (ADR 0009): Ed25519 signatures inside the commit, made
//! with a key kept outside storage and checked against trusted public keys
//! that also come from outside storage.

use std::collections::BTreeMap;
use std::fmt;

use base64::Engine;
use ed25519_dalek::pkcs8::spki::der::pem::LineEnding;
use ed25519_dalek::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePublicKey};
use ed25519_dalek::{Signer as _, Verifier as _};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::model::Commit;

/// Domain separation: these bytes are only ever signed as ledge commits.
const CONTEXT: &[u8] = b"ledge-commit-v1\n";
const ALG: &str = "ed25519";

/// A commit's signature (ADR 0009). Part of the commit, so part of its id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitSignature {
    /// Algorithm: `ed25519`.
    pub alg: String,
    /// Key id: the first 16 hex characters of BLAKE3(public key).
    pub key: String,
    /// The signature, base64url without padding.
    pub sig: String,
}

/// The bytes a commit's signature covers: a context prefix and the commit's
/// canonical JSON without the signature.
fn message(c: &Commit) -> Vec<u8> {
    let mut unsigned = c.clone();
    unsigned.signature = None;
    let mut out = CONTEXT.to_vec();
    out.extend(serde_json::to_vec(&unsigned).expect("serializable"));
    out
}

fn key_id(public: &ed25519_dalek::VerifyingKey) -> String {
    blake3::hash(public.as_bytes()).to_hex()[..16].to_owned()
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

/// A private signing key (never printed).
pub struct SigningKey {
    key: ed25519_dalek::SigningKey,
    id: String,
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKey")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl SigningKey {
    /// From a PKCS#8 PEM private key (`openssl genpkey -algorithm ed25519`).
    ///
    /// # Errors
    /// If the PEM is not an Ed25519 private key.
    pub fn from_pem(pem: &str) -> Result<Self> {
        let key = ed25519_dalek::SigningKey::from_pkcs8_pem(pem)
            .map_err(|e| Error::invalid("signing key (PKCS#8 PEM, Ed25519)", e.to_string()))?;
        Ok(Self::from_dalek(key))
    }

    /// From the 32-byte Ed25519 seed (tests, and keys from a KMS export).
    #[must_use]
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self::from_dalek(ed25519_dalek::SigningKey::from_bytes(seed))
    }

    fn from_dalek(key: ed25519_dalek::SigningKey) -> Self {
        let id = key_id(&key.verifying_key());
        Self { key, id }
    }

    /// Key id (see [`CommitSignature::key`]).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The matching public key.
    #[must_use]
    pub fn public(&self) -> PublicKey {
        PublicKey::from_dalek(self.key.verifying_key())
    }

    /// Sign `c` (its `signature` field is ignored).
    #[must_use]
    pub fn sign(&self, c: &Commit) -> CommitSignature {
        let sig = self.key.sign(&message(c));
        CommitSignature {
            alg: ALG.into(),
            key: self.id.clone(),
            sig: b64().encode(sig.to_bytes()),
        }
    }
}

/// A public key that verifies commit signatures.
#[derive(Clone, PartialEq, Eq)]
pub struct PublicKey {
    key: ed25519_dalek::VerifyingKey,
    id: String,
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicKey")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl PublicKey {
    fn from_dalek(key: ed25519_dalek::VerifyingKey) -> Self {
        Self {
            id: key_id(&key),
            key,
        }
    }

    /// From an SPKI PEM public key (`openssl pkey -pubout`).
    ///
    /// # Errors
    /// If the PEM is not an Ed25519 public key.
    pub fn from_pem(pem: &str) -> Result<Self> {
        let key = ed25519_dalek::VerifyingKey::from_public_key_pem(pem)
            .map_err(|e| Error::invalid("public key (SPKI PEM, Ed25519)", e.to_string()))?;
        Ok(Self::from_dalek(key))
    }

    /// As SPKI PEM.
    ///
    /// # Panics
    /// Never: encoding a valid Ed25519 key can't fail.
    #[must_use]
    pub fn to_pem(&self) -> String {
        self.key
            .to_public_key_pem(LineEnding::LF)
            .expect("an Ed25519 key encodes")
    }

    /// Key id (see [`CommitSignature::key`]).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// What a commit's signature says, against a set of trusted keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verification {
    /// No signature.
    Unsigned,
    /// Signed by this trusted key.
    Valid(String),
    /// Signed, but not verifiably by a trusted key (the reason says why).
    Invalid(String),
}

/// Public keys whose signatures are trusted (configured outside storage).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedKeys {
    keys: BTreeMap<String, PublicKey>,
}

impl TrustedKeys {
    /// Trust these keys.
    #[must_use]
    pub fn new(keys: impl IntoIterator<Item = PublicKey>) -> Self {
        Self {
            keys: keys.into_iter().map(|k| (k.id.clone(), k)).collect(),
        }
    }

    /// Every public key in a PEM bundle (several `PUBLIC KEY` blocks).
    ///
    /// # Errors
    /// If a block is not an Ed25519 public key, or there is none.
    pub fn from_pem_bundle(pem: &str) -> Result<Self> {
        const END: &str = "-----END PUBLIC KEY-----";
        let mut keys = Vec::new();
        let mut rest = pem;
        while let Some(start) = rest.find("-----BEGIN PUBLIC KEY-----") {
            let tail = &rest[start..];
            let end = tail
                .find(END)
                .ok_or_else(|| Error::invalid("public key bundle", "unterminated PEM block"))?;
            keys.push(PublicKey::from_pem(&tail[..end + END.len()])?);
            rest = &tail[end + END.len()..];
        }
        if keys.is_empty() {
            return Err(Error::invalid("public key bundle", "no PUBLIC KEY block"));
        }
        Ok(Self::new(keys))
    }

    /// Add a key.
    pub fn insert(&mut self, key: PublicKey) {
        self.keys.insert(key.id.clone(), key);
    }

    /// The keys, by id.
    pub fn keys(&self) -> impl Iterator<Item = &PublicKey> {
        self.keys.values()
    }

    /// `true` if no key is trusted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Check `c`'s signature.
    #[must_use]
    pub fn verify(&self, c: &Commit) -> Verification {
        let Some(s) = &c.signature else {
            return Verification::Unsigned;
        };
        if s.alg != ALG {
            return Verification::Invalid(format!("unsupported algorithm {:?}", s.alg));
        }
        let Some(key) = self.keys.get(&s.key) else {
            return Verification::Invalid(format!("key {} is not trusted", s.key));
        };
        let Ok(bytes) = b64().decode(&s.sig) else {
            return Verification::Invalid("signature is not base64url".into());
        };
        let Ok(sig) = ed25519_dalek::Signature::from_slice(&bytes) else {
            return Verification::Invalid("signature has the wrong length".into());
        };
        match key.key.verify(&message(c), &sig) {
            Ok(()) => Verification::Valid(s.key.clone()),
            Err(_) => Verification::Invalid(format!("does not verify with key {}", s.key)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::TreeId;

    fn commit() -> Commit {
        Commit {
            format: 1,
            parents: vec![],
            tree: TreeId::of(b"t"),
            generation: 1,
            message: "m".into(),
            committer: "ledge".into(),
            author: Some("alice".into()),
            time_ms: 1,
            metadata: BTreeMap::new(),
            signature: None,
        }
    }

    #[test]
    fn sign_verify_and_tamper() {
        let k = SigningKey::from_seed(&[7; 32]);
        let other = SigningKey::from_seed(&[8; 32]);
        let trusted = TrustedKeys::new([k.public()]);
        let mut c = commit();
        assert_eq!(trusted.verify(&c), Verification::Unsigned);
        c.signature = Some(k.sign(&c));
        assert_eq!(trusted.verify(&c), Verification::Valid(k.id().to_owned()));

        let mut forged = c.clone();
        forged.author = Some("mallory".into());
        assert!(matches!(trusted.verify(&forged), Verification::Invalid(_)));

        let mut foreign = commit();
        foreign.signature = Some(other.sign(&foreign));
        assert!(
            matches!(trusted.verify(&foreign), Verification::Invalid(r) if r.contains("not trusted"))
        );
        // a key id that collides with a trusted one doesn't help either
        let mut spoofed = commit();
        let mut s = other.sign(&spoofed);
        s.key = k.id().to_owned();
        spoofed.signature = Some(s);
        assert!(matches!(trusted.verify(&spoofed), Verification::Invalid(_)));
    }

    #[test]
    fn pem_round_trip_and_bundles() {
        let k = SigningKey::from_seed(&[1; 32]);
        let k2 = SigningKey::from_seed(&[2; 32]);
        let bundle = format!("# old\n{}\n{}", k.public().to_pem(), k2.public().to_pem());
        let t = TrustedKeys::from_pem_bundle(&bundle).unwrap();
        assert_eq!(t.keys().count(), 2);
        assert_eq!(
            PublicKey::from_pem(&k.public().to_pem()).unwrap(),
            k.public()
        );
        assert!(TrustedKeys::from_pem_bundle("nothing").is_err());
        assert!(
            SigningKey::from_pem("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----")
                .is_err()
        );
        assert_eq!(
            format!("{k:?}"),
            format!("SigningKey {{ id: {:?}, .. }}", k.id())
        );
    }

    /// A PKCS#8 key as `openssl genpkey -algorithm ed25519` writes it.
    #[test]
    fn openssl_private_key() {
        // RFC 8410, section 10.3 example private key
        let pem = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEINTuctv5E1hK1bbY8fdp+K06/nwoy/HU++CXqI9EdVhC\n-----END PRIVATE KEY-----\n";
        let k = SigningKey::from_pem(pem).unwrap();
        assert_eq!(k.id().len(), 16);
    }
}
