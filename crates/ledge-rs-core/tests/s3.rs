//! The integration suite ([`common`]) against a real S3 API (RustFS in CI).
//!
//! Skipped unless `S3_ENDPOINT` is set. CI starts RustFS and sets:
//! `S3_ENDPOINT`, `S3_BUCKET`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
//! and `LEDGE_REQUIRE_S3` so that a missing endpoint fails instead of skipping.
#![cfg(feature = "s3")]

mod common;

use std::sync::Arc;

use object_store::ObjectStore;
use object_store::aws::AmazonS3Builder;

fn store() -> Option<Arc<dyn ObjectStore>> {
    let Ok(endpoint) = std::env::var("S3_ENDPOINT") else {
        assert!(
            std::env::var_os("LEDGE_REQUIRE_S3").is_none(),
            "LEDGE_REQUIRE_S3 is set but S3_ENDPOINT is missing"
        );
        eprintln!("S3_ENDPOINT not set; skipping");
        return None;
    };
    let var = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
    let store = AmazonS3Builder::new()
        .with_endpoint(endpoint)
        .with_allow_http(true)
        .with_bucket_name(var("S3_BUCKET", "ledge-test"))
        .with_region(var("AWS_REGION", "us-east-1"))
        .with_access_key_id(var("AWS_ACCESS_KEY_ID", "admin"))
        .with_secret_access_key(var("AWS_SECRET_ACCESS_KEY", "adminadmin"))
        .build()
        .unwrap();
    Some(Arc::new(store))
}

#[tokio::test]
async fn run_branch_flow() {
    let Some(s) = store() else { return };
    common::run_branch_flow(common::repo(s, "flow").await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_merges_and_staging_race() {
    let Some(s) = store() else { return };
    common::concurrent_merges_and_staging_race(common::repo(s, "race").await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conditional_writes() {
    let Some(s) = store() else { return };
    common::conditional_writes(s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_stream_roundtrip() {
    let Some(s) = store() else { return };
    common::large_stream_roundtrip(common::repo(s, "big").await).await;
}

#[tokio::test]
async fn presigned_get_url() {
    if std::env::var("S3_ENDPOINT").is_err() {
        assert!(
            std::env::var_os("LEDGE_REQUIRE_S3").is_none(),
            "LEDGE_REQUIRE_S3 is set but S3_ENDPOINT is missing"
        );
        eprintln!("S3_ENDPOINT not set; skipping");
        return;
    }
    let var = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
    let s3 = AmazonS3Builder::new()
        .with_endpoint(var("S3_ENDPOINT", ""))
        .with_allow_http(true)
        .with_bucket_name(var("S3_BUCKET", "ledge-test"))
        .with_region(var("AWS_REGION", "us-east-1"))
        .with_access_key_id(var("AWS_ACCESS_KEY_ID", "admin"))
        .with_secret_access_key(var("AWS_SECRET_ACCESS_KEY", "adminadmin"))
        .build()
        .unwrap();
    let url = object_store::signer::Signer::signed_url(
        &s3,
        object_store::signer::Method::GET,
        &object_store::path::Path::from("data/00/test"),
        std::time::Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert!(url.as_str().contains("X-Amz-Signature"), "{url}");
}
