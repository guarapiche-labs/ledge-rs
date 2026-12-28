//! Rust half of the Rust <-> Python round-trip test (milestone 1 criterion).
//!
//!     roundtrip write <prefix> <path> <content>   # creates the repo if needed, commits to main
//!     roundtrip read  <prefix> <ref> <path>       # prints the bytes at <ref>:<path>
//!
//! S3 settings from `S3_ENDPOINT`, `S3_BUCKET`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`.
//! Driven by `crates/ledge-rs-py/tests/test_roundtrip_s3.py`.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{Error, RepoOptions, Repository, TreeConfig};
use object_store::aws::AmazonS3Builder;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let var = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
    let store = Arc::new(
        AmazonS3Builder::new()
            .with_endpoint(var("S3_ENDPOINT", "http://127.0.0.1:9000"))
            .with_allow_http(true)
            .with_bucket_name(var("S3_BUCKET", "ledge-test"))
            .with_region(var("AWS_REGION", "us-east-1"))
            .with_access_key_id(var("AWS_ACCESS_KEY_ID", "admin"))
            .with_secret_access_key(var("AWS_SECRET_ACCESS_KEY", "adminadmin"))
            .build()
            .expect("s3 client"),
    );
    let opts = || RepoOptions {
        committer: "rust-roundtrip".into(),
        ..RepoOptions::default()
    };
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["write", prefix, path, content] => {
            let repo = match Repository::open(store.clone(), prefix, opts()).await {
                Ok(r) => r,
                Err(Error::NotFound(_)) => {
                    {
                        let r = Repository::create(
                            store,
                            prefix,
                            "main",
                            TreeConfig::default(),
                            opts(),
                        )
                        .await
                        .unwrap();
                        r.set_protected_branches(vec![]).await.unwrap(); // the round trip commits to main
                        r
                    }
                }
                Err(e) => panic!("{e}"),
            };
            let entry = repo.upload(Bytes::from(content.to_string())).await.unwrap();
            let changes = BTreeMap::from([((*path).to_string(), Some(entry))]);
            let id = repo
                .commit_changes(
                    "main",
                    changes,
                    ledge_rs_core::ExpectedHead::Any,
                    "written from Rust",
                    BTreeMap::new(),
                )
                .await
                .unwrap();
            println!("{id}");
        }
        ["read", prefix, reference, path] => {
            let repo = Repository::open(store, prefix, opts()).await.unwrap();
            let data = repo
                .get(reference, path)
                .await
                .unwrap()
                .expect("path exists");
            std::io::stdout().write_all(&data).unwrap();
        }
        _ => {
            eprintln!(
                "usage: roundtrip write <prefix> <path> <content> | read <prefix> <ref> <path>"
            );
            std::process::exit(2);
        }
    }
}
