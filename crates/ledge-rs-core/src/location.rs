//! Parse a storage location string into an object store and a key prefix.
//!
//! - a directory path or `file:///path` → [`LocalStore`] (compare-and-swap via `flock`)
//! - `s3://bucket/prefix` → S3 (feature `s3`), configured with the standard
//!   `AWS_*` environment variables (`AWS_ENDPOINT_URL`, `AWS_REGION`,
//!   credentials, `AWS_ALLOW_HTTP`, …)
//! - `memory://` → a fresh in-memory store (tests)

use std::sync::Arc;

use object_store::ObjectStore;

use crate::error::{Error, Result};
use crate::local::LocalStore;

/// `(store, prefix)` for a location string (see module docs).
pub fn parse(location: &str) -> Result<(Arc<dyn ObjectStore>, String)> {
    if location == "memory://" {
        return Ok((
            Arc::new(object_store::memory::InMemory::new()),
            String::new(),
        ));
    }
    if let Some(rest) = location.strip_prefix("s3://") {
        return s3(rest);
    }
    let dir = location.strip_prefix("file://").unwrap_or(location);
    if dir.contains("://") {
        return Err(Error::invalid(
            "storage location (use a path, file://, s3:// or memory://)",
            location,
        ));
    }
    Ok((LocalStore::arc(dir)?, String::new()))
}

#[cfg(feature = "s3")]
fn s3(rest: &str) -> Result<(Arc<dyn ObjectStore>, String)> {
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let s3 = object_store::aws::AmazonS3Builder::from_env()
        .with_bucket_name(bucket)
        .build()?;
    Ok((Arc::new(s3), prefix.trim_matches('/').to_owned()))
}

#[cfg(not(feature = "s3"))]
fn s3(rest: &str) -> Result<(Arc<dyn ObjectStore>, String)> {
    Err(Error::invalid(
        "storage location (built without the `s3` feature)",
        format!("s3://{rest}"),
    ))
}
