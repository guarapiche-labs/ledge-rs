//! Parse a storage location string into an object store and a key prefix.
//!
//! - a directory path or `file:///path` → [`LocalStore`] (compare-and-swap via `flock`)
//! - `s3://bucket/prefix` → S3 (feature `s3`), configured with the standard
//!   `AWS_*` environment variables (`AWS_ENDPOINT_URL`, `AWS_REGION`,
//!   credentials, `AWS_ALLOW_HTTP`, …)
//! - `az://container/prefix` (also `azure://`, `adl://`, `abfs://`, `abfss://`,
//!   and `abfss://container@account.dfs.core.windows.net/prefix`) → Azure Blob
//!   Storage / ADLS Gen2 (feature `azure`), configured with the standard
//!   `AZURE_*` environment variables (`AZURE_STORAGE_ACCOUNT_NAME`, a key, SAS,
//!   client secret, workload identity via `AZURE_FEDERATED_TOKEN_FILE`, managed
//!   identity, or `AZURE_STORAGE_USE_EMULATOR=true` for Azurite)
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
    if let Some((scheme, rest)) = location.split_once("://")
        && AZURE_SCHEMES.contains(&scheme)
    {
        return azure(scheme, rest);
    }
    let dir = location.strip_prefix("file://").unwrap_or(location);
    if dir.contains("://") {
        return Err(Error::invalid(
            "storage location (use a path, file://, s3://, az:// or memory://)",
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

/// URL schemes understood as Azure Blob Storage / ADLS Gen2.
const AZURE_SCHEMES: &[&str] = &["az", "azure", "adl", "abfs", "abfss"];

/// Split `scheme://<authority>/<prefix>` into the URL that configures the
/// client (the authority is a container, or
/// `container@account.dfs.core.windows.net`) and the repository prefix.
fn split_azure(scheme: &str, rest: &str) -> Result<(String, String)> {
    let (authority, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() || authority.starts_with('@') {
        return Err(Error::invalid(
            "storage location (missing the container name)",
            format!("{scheme}://{rest}"),
        ));
    }
    Ok((
        format!("{scheme}://{authority}"),
        prefix.trim_matches('/').to_owned(),
    ))
}

#[cfg(feature = "azure")]
fn azure(scheme: &str, rest: &str) -> Result<(Arc<dyn ObjectStore>, String)> {
    let (url, prefix) = split_azure(scheme, rest)?;
    let az = object_store::azure::MicrosoftAzureBuilder::from_env()
        .with_url(url)
        .build()?;
    Ok((Arc::new(az), prefix))
}

#[cfg(not(feature = "azure"))]
fn azure(scheme: &str, rest: &str) -> Result<(Arc<dyn ObjectStore>, String)> {
    split_azure(scheme, rest)?;
    Err(Error::invalid(
        "storage location (built without the `azure` feature)",
        format!("{scheme}://{rest}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_scheme_is_rejected() {
        let Err(e) = parse("gs://bucket/x") else {
            panic!("gs:// should be rejected")
        };
        assert!(e.to_string().contains("az://"), "{e}");
    }

    #[test]
    fn azure_locations_split() {
        let cases = [
            ("az", "data/lake/repos/", "az://data", "lake/repos"),
            ("azure", "data", "azure://data", ""),
            (
                "abfss",
                "data@acct.dfs.core.windows.net/a/b",
                "abfss://data@acct.dfs.core.windows.net",
                "a/b",
            ),
        ];
        for (scheme, rest, url, prefix) in cases {
            let got = split_azure(scheme, rest).unwrap();
            assert_eq!(
                got,
                (url.to_owned(), prefix.to_owned()),
                "{scheme}://{rest}"
            );
        }
        assert!(split_azure("az", "/prefix").is_err());
        assert!(parse("az:///prefix").is_err());
    }

    /// The split URLs are ones `object_store` accepts (nothing is contacted).
    #[cfg(feature = "azure")]
    #[test]
    fn azure_urls_build() {
        for url in [
            "az://data",
            "abfss://data@acct.dfs.core.windows.net",
            "adl://data",
        ] {
            let b = object_store::azure::MicrosoftAzureBuilder::new()
                .with_account("acct")
                .with_access_key("a2V5")
                .with_url(url);
            assert!(b.build().is_ok(), "{url}");
        }
    }
}
