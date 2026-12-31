//! The integration suite ([`common`]) against Azure Blob Storage (Azurite in CI).
//!
//! Skipped unless `AZURE_TEST_LOCATION` is set to an Azure location, for
//! example `az://ledge-test`; the client is configured from the standard
//! `AZURE_*` variables, exactly as `location::parse` does in the server.
//! CI starts Azurite and sets `AZURE_STORAGE_USE_EMULATOR=true`, and
//! `LEDGE_REQUIRE_AZURE` so that a missing location fails instead of skipping.
#![cfg(feature = "azure")]

mod common;

use std::sync::Arc;

use object_store::ObjectStore;

fn store() -> Option<Arc<dyn ObjectStore>> {
    let Ok(location) = std::env::var("AZURE_TEST_LOCATION") else {
        assert!(
            std::env::var_os("LEDGE_REQUIRE_AZURE").is_none(),
            "LEDGE_REQUIRE_AZURE is set but AZURE_TEST_LOCATION is missing"
        );
        eprintln!("AZURE_TEST_LOCATION not set; skipping");
        return None;
    };
    let (store, prefix) = ledge_rs_core::location::parse(&location).unwrap();
    assert!(prefix.is_empty(), "use a bare container: az://<container>");
    Some(store)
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
async fn parse_full_exposes_signer_and_plain_base() {
    let Ok(location) = std::env::var("AZURE_TEST_LOCATION") else {
        assert!(
            std::env::var_os("LEDGE_REQUIRE_AZURE").is_none(),
            "LEDGE_REQUIRE_AZURE is set but AZURE_TEST_LOCATION is missing"
        );
        eprintln!("AZURE_TEST_LOCATION not set; skipping");
        return;
    };
    let parsed = ledge_rs_core::location::parse_full(&location).unwrap();
    assert!(parsed.signer.is_some());
    assert!(parsed.plain_base.is_some());
}
