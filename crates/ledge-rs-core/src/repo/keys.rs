//! Where things live in storage, and what callers may name: object keys
//! (refs, commits, staging, retired-commit markers), JSON encoding of
//! records, ref expressions (`main~2^2`), and name, path and entry
//! validation.

use bytes::Bytes;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::CommitId;

pub(super) fn new_token() -> String {
    ulid::Ulid::generate().to_string().to_lowercase()
}

pub(super) fn to_json<T: Serialize>(v: &T) -> Bytes {
    Bytes::from(serde_json::to_vec(v).expect("serializable"))
}

pub(super) fn from_json<T: DeserializeOwned>(b: &[u8], key: &str) -> Result<T> {
    serde_json::from_slice(b).map_err(|e| Error::corrupt(key, e))
}

pub(super) fn branch_key(name: &str) -> String {
    format!("_ledge/refs/branches/{name}")
}

pub(super) fn tag_key(name: &str) -> String {
    format!("_ledge/refs/tags/{name}")
}

pub(super) fn commit_key(id: &CommitId) -> String {
    // Sharded by the first byte so a prefix lookup lists one small directory.
    let hex = id.to_string();
    format!("_ledge/commits/{}/{hex}", &hex[..2])
}

/// Prefix of the markers of retired commits (design 0016).
pub(crate) const RETIRED_PREFIX: &str = "_ledge/gc/retired";

/// Marker of a retired commit: GC deleted (some of) its data (design 0016).
pub(crate) fn retired_key(id: &CommitId) -> String {
    let hex = id.to_string();
    format!("{RETIRED_PREFIX}/{}/{hex}", &hex[..2])
}

/// State stored at `_ledge/gc/retired/<xx>/<commit-id>` (design 0016, #385).
///
/// Markers are never deleted. Always encode with [`Self::encode`] (not
/// `to_json`), because `Retired` must be stored as empty bytes (`b""`) to
/// match pre-#385 markers and let GC skip them via `list_meta` (`size == 0`)
/// without issuing `GET`s.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub(super) enum RetiredMarker {
    /// Claimed by a GC run before re-reading refs.
    Claiming { run: String },
    /// Spared when the claiming run's ref re-read found the commit live again.
    Released,
    /// Permanently retired.
    Retired,
}

impl RetiredMarker {
    pub(super) fn encode(&self) -> Bytes {
        match self {
            Self::Retired => Bytes::new(),
            Self::Claiming { .. } | Self::Released => to_json(self),
        }
    }
}

pub(super) fn decode_retired_marker(bytes: &[u8], key: &str) -> Result<RetiredMarker> {
    if bytes.is_empty() {
        return Ok(RetiredMarker::Retired);
    }
    from_json(bytes, key)
}

/// Minimum length of an abbreviated commit id (as in git).
pub(super) const MIN_PREFIX: usize = 4;

/// Split `main~2^2` into `("main", [Tilde(2), Caret(2)])`.
pub(super) fn parse_ref_expr(reference: &str) -> Result<(&str, Vec<(char, usize)>)> {
    let bad = || Error::invalid("ref expression", reference);
    let split = reference.find(['~', '^']).unwrap_or(reference.len());
    let (base, mut rest) = reference.split_at(split);
    if base.is_empty() {
        return Err(bad());
    }
    let mut ops = Vec::new();
    while let Some(op) = rest.chars().next() {
        rest = &rest[1..];
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let n = if digits == 0 {
            1
        } else {
            rest[..digits].parse().map_err(|_| bad())?
        };
        rest = &rest[digits..];
        ops.push((op, n));
    }
    Ok((base, ops))
}

pub(super) fn staging_prefix(token: &str) -> String {
    format!("_ledge/staging/{token}/")
}

pub(super) fn staging_key(token: &str, path: &str) -> String {
    // Hashing keeps keys short (S3 caps keys at 1024 bytes) and spreads load.
    let h = blake3::hash(path.as_bytes()).to_hex();
    format!("{}{}", staging_prefix(token), &h[..40])
}

/// Prefix of compacted staging runs (design 0026). Kept outside `_ledge/staging/`
/// so older readers never list or try to decode indexes/segments as records.
pub(super) const STAGING_COMPACT_PREFIX: &str = "_ledge/staging-compact";

pub(super) fn staging_compact_run_prefix(token: &str, run_id: &str) -> String {
    format!("{STAGING_COMPACT_PREFIX}/{token}/{run_id}/")
}

pub(super) fn staging_compact_index_key(token: &str, run_id: &str) -> String {
    format!("{STAGING_COMPACT_PREFIX}/{token}/{run_id}/index.json")
}

pub(super) fn staging_compact_segment_key(token: &str, run_id: &str, seq: usize) -> String {
    format!("{STAGING_COMPACT_PREFIX}/{token}/{run_id}/{seq}.jsonl")
}

pub(super) fn validate_name(what: &'static str, name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !name.starts_with(['.', '-']);
    if ok {
        Ok(())
    } else {
        Err(Error::invalid(what, name))
    }
}

/// Entries supplied by callers (`commit_changes`, `put_entry`) may only point
/// at data objects in this repository's `data/` area, never at metadata.
pub(super) fn validate_entry(entry: &Entry) -> Result<()> {
    let a = &entry.address;
    let ok = a.strip_prefix("data/").is_some_and(|rest| {
        let mut parts = rest.split('/');
        matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some(shard), Some(id), None)
                if shard.len() == 2
                    && !id.is_empty()
                    && shard.bytes().chain(id.bytes()).all(|b| b.is_ascii_alphanumeric())
        )
    });
    if ok {
        Ok(())
    } else {
        Err(Error::invalid(
            "entry address (must be data/<xx>/<id>)",
            a.clone(),
        ))
    }
}

pub(super) fn validate_path(path: &str) -> Result<()> {
    if path.is_empty() || path.len() > 4096 || path.starts_with('/') || path.contains('\0') {
        return Err(Error::invalid("path", path));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_marker_encode_and_decode() {
        assert_eq!(RetiredMarker::Retired.encode(), Bytes::new());
        assert_eq!(
            RetiredMarker::Released.encode().as_ref(),
            br#"{"state":"released"}"#
        );
        let claiming = RetiredMarker::Claiming {
            run: "01abc".to_owned(),
        };
        assert_eq!(
            claiming.encode().as_ref(),
            br#"{"state":"claiming","run":"01abc"}"#
        );

        assert_eq!(
            decode_retired_marker(b"", "k").unwrap(),
            RetiredMarker::Retired
        );
        assert_eq!(
            decode_retired_marker(br#"{"state":"retired"}"#, "k").unwrap(),
            RetiredMarker::Retired
        );
        assert_eq!(
            decode_retired_marker(br#"{"state":"released"}"#, "k").unwrap(),
            RetiredMarker::Released
        );
        assert_eq!(
            decode_retired_marker(br#"{"state":"claiming","run":"01abc"}"#, "k").unwrap(),
            claiming
        );
        assert!(matches!(
            decode_retired_marker(b"{not json", "k").unwrap_err(),
            Error::Corrupt { .. }
        ));
    }
}
