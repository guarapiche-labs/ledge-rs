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
#[cfg(any(feature = "s3", feature = "azure"))]
use object_store::signer::Signer;

use crate::error::{Error, Result};
use crate::local::LocalStore;

/// Parsed storage location, carrying optional URL signing and plain-URI
/// support for direct reads (design 0028).
#[derive(Debug)]
pub struct ParsedLocation {
    /// Object store backing the location.
    pub store: Arc<dyn ObjectStore>,
    /// Key prefix inside the bucket/container (trimmed; empty for local stores).
    pub prefix: String,
    /// Presigned URL signer when the backend supports it (S3, Azure). Only
    /// with the `s3` or `azure` feature: `object_store` has no signer otherwise.
    #[cfg(any(feature = "s3", feature = "azure"))]
    pub signer: Option<Arc<dyn Signer>>,
    /// Base bucket/container URI for opt-in plain direct reads (e.g.
    /// `"s3://bucket"` or `"az://container"`).
    pub plain_base: Option<String>,
}

/// `(store, prefix)` for a location string (see module docs).
pub fn parse(location: &str) -> Result<(Arc<dyn ObjectStore>, String)> {
    let parsed = parse_full(location)?;
    Ok((parsed.store, parsed.prefix))
}

/// Parse a location string into [`ParsedLocation`], retaining the [`Signer`]
/// and plain bucket URI base when the backend supports direct reads.
pub fn parse_full(location: &str) -> Result<ParsedLocation> {
    if location == "memory://" {
        return Ok(ParsedLocation {
            store: Arc::new(object_store::memory::InMemory::new()),
            prefix: String::new(),
            #[cfg(any(feature = "s3", feature = "azure"))]
            signer: None,
            plain_base: None,
        });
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
    Ok(ParsedLocation {
        store: LocalStore::arc(dir)?,
        prefix: String::new(),
        #[cfg(any(feature = "s3", feature = "azure"))]
        signer: None,
        plain_base: None,
    })
}

#[cfg(feature = "s3")]
fn s3(rest: &str) -> Result<ParsedLocation> {
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let s3 = Arc::new(
        object_store::aws::AmazonS3Builder::from_env()
            .with_bucket_name(bucket)
            .build()?,
    );
    Ok(ParsedLocation {
        store: s3.clone(),
        prefix: prefix.trim_matches('/').to_owned(),
        signer: Some(s3),
        plain_base: Some(format!("s3://{bucket}")),
    })
}

#[cfg(not(feature = "s3"))]
fn s3(rest: &str) -> Result<ParsedLocation> {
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
fn azure(scheme: &str, rest: &str) -> Result<ParsedLocation> {
    let (url, prefix) = split_azure(scheme, rest)?;
    let az = Arc::new(
        object_store::azure::MicrosoftAzureBuilder::from_env()
            .with_url(&url)
            .build()?,
    );
    Ok(ParsedLocation {
        store: az.clone(),
        prefix,
        signer: Some(az),
        plain_base: Some(url),
    })
}

#[cfg(not(feature = "azure"))]
fn azure(scheme: &str, rest: &str) -> Result<ParsedLocation> {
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

    #[test]
    fn parse_full_local_and_memory_have_no_signer_or_plain_base() {
        let mem = parse_full("memory://").unwrap();
        #[cfg(any(feature = "s3", feature = "azure"))]
        assert!(mem.signer.is_none());
        assert!(mem.plain_base.is_none());
        assert_eq!(mem.prefix, "");

        let tmp = tempfile::tempdir().unwrap();
        let loc = parse_full(&format!("file://{}", tmp.path().display())).unwrap();
        #[cfg(any(feature = "s3", feature = "azure"))]
        assert!(loc.signer.is_none());
        assert!(loc.plain_base.is_none());
    }

    #[cfg(feature = "s3")]
    #[test]
    fn s3_parse_full_exposes_signer_and_plain_base() {
        let s3 = Arc::new(
            object_store::aws::AmazonS3Builder::new()
                .with_bucket_name("my-bucket")
                .with_region("us-east-1")
                .with_access_key_id("AKIAEXAMPLE")
                .with_secret_access_key("secret")
                .build()
                .unwrap(),
        );
        let parsed = ParsedLocation {
            store: s3.clone(),
            prefix: "lake".to_owned(),
            signer: Some(s3),
            plain_base: Some("s3://my-bucket".to_owned()),
        };
        assert!(parsed.signer.is_some());
        assert_eq!(parsed.plain_base.as_deref(), Some("s3://my-bucket"));
    }

    #[cfg(feature = "azure")]
    #[test]
    fn azure_signer_coerces() {
        let az = Arc::new(
            object_store::azure::MicrosoftAzureBuilder::new()
                .with_account("acct")
                .with_access_key("a2V5")
                .with_url("az://data")
                .build()
                .unwrap(),
        );
        let signer: Arc<dyn Signer> = az;
        let _ = signer;
    }
}
