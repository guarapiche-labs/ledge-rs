//! End-to-end signed-commit fidelity between `ledge-server` and `ledge-rs-client` (#145).
//!
//! Verifies that commits retrieved over HTTP (`commit_info`, `log`) re-serialize
//! to the exact canonical bytes stored in object storage and pass offline
//! Ed25519 signature verification (`TrustedKeys::verify`), including when the
//! caller passes `author == Some(committer)`.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_client::{Client, Credentials};
use ledge_rs_core::{
    CommitId, ObjectOptions, PublicKey, Repo, RepoOptions, Repository, SigningKey, TrustedKeys,
    Verification,
};
use ledge_rs_server::identity::AuthMode;
use ledge_rs_server::{AppState, Catalog, router};
use object_store::ObjectStore;
use object_store::memory::InMemory;

#[tokio::test]
async fn client_decoded_commits_match_stored_bytes_and_verify_offline() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let key = Arc::new(SigningKey::from_seed(&[0x29; 32]));
    let catalog = Catalog::new(store.clone(), "lake").with_signing(Some(key.clone()), None);
    let state = Arc::new(AppState {
        catalog,
        auth: AuthMode::None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });

    let base_url = format!("http://{addr}");
    let client = Client::new(&base_url, Credentials::None).unwrap();
    let remote = client.create_repo("sales", "main").await.unwrap();
    remote.create_branch("dev", "main").await.unwrap();

    // Fetch public key from `/api/v1/signing-keys`, as an offline client does.
    let keys_json: serde_json::Value = reqwest::get(format!("{base_url}/api/v1/signing-keys"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pem = keys_json["trusted"][0]["public_key"].as_str().unwrap();
    let trusted = TrustedKeys::new([PublicKey::from_pem(pem).unwrap()]);

    // 1. Commit where caller explicitly sets `author == committer` ("anonymous" under `--auth none`).
    //    Before #145, the server stored & signed `"author":"anonymous"`, while `ledge-rs-client`
    //    stripped `author` to `None`, breaking offline `TrustedKeys::verify`.
    remote
        .put(
            "dev",
            "a.txt",
            Bytes::from_static(b"1"),
            &ObjectOptions::default(),
        )
        .await
        .unwrap();
    let c_same_author = remote
        .commit(
            "dev",
            "same author",
            BTreeMap::new(),
            Some("anonymous".into()),
        )
        .await
        .unwrap()
        .id;

    // 2. Commit with a distinct author, multi-key metadata, and characters needing JSON escaping.
    remote
        .put(
            "dev",
            "b.txt",
            Bytes::from_static(b"2"),
            &ObjectOptions::default(),
        )
        .await
        .unwrap();
    let meta = BTreeMap::from([
        ("z-key".into(), "line1\nline2\t\"quoted\"\\slash".into()),
        ("a-key".into(), "café 🚀 \u{0007}".into()),
    ]);
    let c_distinct = remote
        .commit(
            "dev",
            "distinct \"author\" & unicode",
            meta,
            Some("alice@example.com".into()),
        )
        .await
        .unwrap()
        .id;

    // Open embedded directly on storage to inspect the exact stored commits.
    let embedded = Repository::open(store, "lake/repos/sales", RepoOptions::default())
        .await
        .unwrap();

    for id in [c_same_author, c_distinct] {
        let from_client = remote.commit_info(id).await.unwrap();
        let from_storage = embedded.commit_info(id).await.unwrap();
        assert_eq!(from_client, from_storage);

        let reencoded = serde_json::to_vec(&from_client).unwrap();
        assert_eq!(CommitId::of(&reencoded), id);
        assert_eq!(
            trusted.verify(&from_client),
            Verification::Valid(key.id().to_owned())
        );
    }

    assert_eq!(
        remote.commit_info(c_same_author).await.unwrap().author,
        None
    );
    assert_eq!(
        remote
            .commit_info(c_distinct)
            .await
            .unwrap()
            .author
            .as_deref(),
        Some("alice@example.com")
    );

    // Every commit in `log` (including root) also verifies offline on the client.
    for (id, commit) in remote.log("dev", 10).await.unwrap() {
        assert_eq!(CommitId::of(&serde_json::to_vec(&commit).unwrap()), id);
        assert_eq!(
            trusted.verify(&commit),
            Verification::Valid(key.id().to_owned())
        );
    }
}
