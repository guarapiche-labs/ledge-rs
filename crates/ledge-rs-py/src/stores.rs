//! Opening storage and servers: the HTTP client for `connect`, and the S3 and
//! Azure object stores.

use std::sync::Arc;

use ledge_rs_client::{Client, Credentials, DirectReadMode};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::azure::{MicrosoftAzure, MicrosoftAzureBuilder};
use pyo3::prelude::*;

use crate::errors::{LedgeError, invalid_argument, to_py};

/// Parse an optional direct-read mode string (`"auto"`, `"always"`, `"never"`),
/// falling back to `LEDGE_DIRECT_READ_MODE` when unset.
pub(crate) fn parse_direct_mode(direct: Option<&str>) -> PyResult<DirectReadMode> {
    match direct {
        Some(s) => s.parse::<DirectReadMode>().map_err(to_py),
        None => DirectReadMode::from_env().map_err(to_py),
    }
}

/// An HTTP client for `url` with explicit or environment credentials.
pub(crate) fn client(
    url: &str,
    token: Option<String>,
    token_file: Option<std::path::PathBuf>,
    access_key_id: Option<String>,
    secret: Option<String>,
    direct: Option<&str>,
) -> PyResult<Client> {
    let creds = match (token, token_file, access_key_id, secret) {
        (Some(t), None, None, None) => Credentials::Bearer(t),
        (None, Some(f), None, None) => Credentials::BearerFile(f),
        (None, None, Some(id), Some(s)) => Credentials::AccessKey {
            access_key_id: id,
            secret: s,
        },
        (None, None, None, None) => Credentials::from_env(),
        _ => {
            return Err(invalid_argument(
                "pass one of: token, token_file, or access_key_id + secret",
            ));
        }
    };
    let mode = parse_direct_mode(direct)?;
    Ok(Client::new(url, creds)
        .map_err(to_py)?
        .with_direct_reads(mode))
}

/// An S3 object store; unset arguments fall back to the `AWS_*` environment variables.
pub(crate) fn s3_store(
    bucket: &str,
    endpoint: Option<&str>,
    region: Option<&str>,
    access_key_id: Option<&str>,
    secret_access_key: Option<&str>,
    allow_http: bool,
) -> PyResult<Arc<AmazonS3>> {
    let mut b = AmazonS3Builder::from_env()
        .with_bucket_name(bucket)
        .with_allow_http(allow_http);
    if let Some(v) = endpoint {
        b = b.with_endpoint(v);
    }
    if let Some(v) = region {
        b = b.with_region(v);
    }
    if let Some(v) = access_key_id {
        b = b.with_access_key_id(v);
    }
    if let Some(v) = secret_access_key {
        b = b.with_secret_access_key(v);
    }
    Ok(Arc::new(
        b.build().map_err(|e| LedgeError::new_err(e.to_string()))?,
    ))
}

/// An Azure Blob Storage / ADLS Gen2 container; unset arguments fall back to
/// the standard `AZURE_*` environment variables (workload identity, managed
/// identity, client secret, SAS, key).
pub(crate) fn azure_store(
    container: &str,
    account: Option<&str>,
    access_key: Option<&str>,
    use_emulator: bool,
) -> PyResult<Arc<MicrosoftAzure>> {
    let mut b = MicrosoftAzureBuilder::from_env().with_container_name(container);
    if use_emulator {
        b = b.with_use_emulator(true);
    }
    if let Some(v) = account {
        b = b.with_account(v);
    }
    if let Some(v) = access_key {
        b = b.with_access_key(v);
    }
    Ok(Arc::new(
        b.build().map_err(|e| LedgeError::new_err(e.to_string()))?,
    ))
}
