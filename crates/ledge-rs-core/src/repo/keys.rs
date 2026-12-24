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
