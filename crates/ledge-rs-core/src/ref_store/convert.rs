//! Shared conversion, path-prefix, and error-mapping helpers for `RefStore`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use object_store::path::Path;
use object_store::{Attribute, Attributes, ObjectMeta};

use crate::entry::Entry;
use crate::error::Error;
use crate::repo::ObjectOptions;

pub(super) const STORE_NAME: &str = "RefStore";

fn millis_to_system_time(mtime_ms: i64) -> SystemTime {
    // Keep within chrono::DateTime<Utc>'s valid ±262,000-year range so `.into()` cannot panic.
    const MAX_ABS_MS: u64 = 8_000_000_000_000_000;
    let abs = mtime_ms.unsigned_abs();
    if abs > MAX_ABS_MS {
        return UNIX_EPOCH;
    }
    let delta = Duration::from_millis(abs);
    if mtime_ms >= 0 {
        UNIX_EPOCH.checked_add(delta).unwrap_or(UNIX_EPOCH)
    } else {
        UNIX_EPOCH.checked_sub(delta).unwrap_or(UNIX_EPOCH)
    }
}

pub(super) fn entry_to_meta(location: Path, entry: &Entry) -> ObjectMeta {
    ObjectMeta {
        location,
        last_modified: millis_to_system_time(entry.mtime_ms).into(),
        size: entry.size,
        e_tag: (!entry.checksum.is_empty()).then(|| entry.checksum.clone()),
        version: None,
    }
}

pub(super) fn entry_to_attributes(entry: &Entry) -> Attributes {
    let mut attrs = Attributes::new();
    if let Some(ct) = &entry.content_type {
        attrs.insert(Attribute::ContentType, ct.clone().into());
    }
    for (k, v) in &entry.metadata {
        attrs.insert(Attribute::Metadata(k.clone().into()), v.clone().into());
    }
    attrs
}

pub(super) fn attributes_to_object_options(
    attrs: &Attributes,
) -> object_store::Result<ObjectOptions> {
    let mut opts = ObjectOptions::default();
    for (k, v) in attrs {
        match k {
            Attribute::ContentType => {
                opts.content_type = Some(v.as_ref().to_owned());
            }
            Attribute::Metadata(key) => {
                opts.metadata.insert(key.to_string(), v.as_ref().to_owned());
            }
            other => return Err(not_supported(&format!("attribute {other:?}"))),
        }
    }
    Ok(opts)
}

pub(super) fn map_error(err: Error, path: &Path) -> object_store::Error {
    match err {
        Error::Store(e) => e,
        Error::NotFound(_) | Error::CommitCollected(_) => object_store::Error::NotFound {
            path: path.to_string(),
            source: Box::new(err),
        },
        Error::AlreadyExists(_) => object_store::Error::AlreadyExists {
            path: path.to_string(),
            source: Box::new(err),
        },
        Error::Unauthenticated(_) => object_store::Error::Unauthenticated {
            path: path.to_string(),
            source: Box::new(err),
        },
        Error::Forbidden(_) => object_store::Error::PermissionDenied {
            path: path.to_string(),
            source: Box::new(err),
        },
        other => generic(other),
    }
}

pub(super) fn generic(
    source: impl std::error::Error + Send + Sync + 'static,
) -> object_store::Error {
    object_store::Error::Generic {
        store: STORE_NAME,
        source: Box::new(source),
    }
}

pub(super) fn generic_msg(msg: impl Into<String>) -> object_store::Error {
    object_store::Error::Generic {
        store: STORE_NAME,
        source: msg.into().into(),
    }
}

pub(super) fn not_found(path: &Path) -> object_store::Error {
    object_store::Error::NotFound {
        path: path.to_string(),
        source: format!("object {path} not found").into(),
    }
}

pub(super) fn not_supported(op: &str) -> object_store::Error {
    object_store::Error::NotSupported {
        source: format!("{STORE_NAME}: {op} is not supported").into(),
    }
}

/// Convert an `object_store` prefix to a directory prefix (`""` or `"foo/"`).
///
/// Appending `/` ensures listing `"foo"` matches `"foo/..."` and not
/// `"foo.bar/..."` or a file named `"foo"`.
pub(super) fn dir_prefix(prefix: Option<&Path>) -> String {
    match prefix {
        Some(p) if !p.as_ref().is_empty() => format!("{}/", p.as_ref()),
        _ => String::new(),
    }
}

pub(super) fn require_non_empty(path: &Path) -> object_store::Result<&str> {
    let s = path.as_ref();
    if s.is_empty() {
        Err(generic_msg("object path must not be empty"))
    } else {
        Ok(s)
    }
}
