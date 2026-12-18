//! Signed commits (ADR 0009): every commit a signing handle creates is
//! signed; forgeries written straight to storage are detected.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{
    Commit, CommitId, MergeOptions, RepoOptions, Repository, SigningKey, TreeConfig, TrustedKeys,
};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

fn opts(signer: Option<&Arc<SigningKey>>) -> RepoOptions {
    RepoOptions {
        signer: signer.cloned(),
        ..RepoOptions::default()
    }
}

async fn create(store: &Arc<dyn ObjectStore>, o: RepoOptions) -> Repository {
    let r = Repository::create(store.clone(), "", "main", TreeConfig::default(), o)
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

/// Write `c` straight to storage, as an attacker with bucket access would,
/// and point `branch` at it.
async fn forge(store: &Arc<dyn ObjectStore>, r: &Repository, branch: &str, c: &Commit) -> CommitId {
    let bytes = serde_json::to_vec(c).unwrap();
    let id = CommitId::of(&bytes);
    let hex = id.to_string();
    store
        .put(
            &Path::from(format!("_ledge/commits/{}/{hex}", &hex[..2])),
            PutPayload::from(bytes),
        )
        .await
        .unwrap();
    let mut state = r.branch_state(branch).await.unwrap();
    state.commit = id;
    state.seq += 1;
    store
        .put(
            &Path::from(format!("_ledge/refs/branches/{branch}")),
            PutPayload::from(serde_json::to_vec(&state).unwrap()),
        )
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn every_commit_is_signed_and_verifies() {
    let key = Arc::new(SigningKey::from_seed(&[3; 32]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = create(&store, opts(Some(&key))).await;
    r.put("main", "a", Bytes::from_static(b"1")).await.unwrap();
    r.commit("main", "c1", BTreeMap::new()).await.unwrap();
    r.create_branch("dev", "main").await.unwrap();
    let up = r.upload(Bytes::from_static(b"2")).await.unwrap();
    r.commit_changes(
        "dev",
        BTreeMap::from([("b".into(), Some(up))]),
        "batch",
        BTreeMap::new(),
    )
    .await
    .unwrap();
    r.merge("dev", "main", &MergeOptions::default())
        .await
        .unwrap();
    r.revert("main", "main", Some(1)).await.unwrap();

    let rep = r.verify_signatures("main").await.unwrap();
    assert!(rep.is_clean(), "{rep:?}");
    assert_eq!(rep.signed, rep.commits, "root, c1, batch, merge, revert");
    assert_eq!(rep.verified, rep.commits);
    assert_eq!(rep.commits, 5);
    let head = r
        .commit_info(r.resolve("main").await.unwrap())
        .await
        .unwrap();
    assert_eq!(head.signature.unwrap().key, key.id());
}

#[tokio::test]
async fn unsigned_commits_keep_their_ids() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = create(&store, opts(None)).await;
    r.put("main", "a", Bytes::from_static(b"1")).await.unwrap();
    let id = r.commit("main", "c1", BTreeMap::new()).await.unwrap();
    let c = r.commit_info(id).await.unwrap();
    let bytes = serde_json::to_vec(&c).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("signature"));
    assert_eq!(CommitId::of(&bytes), id);
    let rep = r.verify_signatures("main").await.unwrap();
    assert!(rep.is_clean() && rep.signed == 0, "{rep:?}");
}

/// Turning signing on later: old unsigned history is fine, new commits are signed.
#[tokio::test]
async fn enabling_signing_on_an_existing_repository() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let plain = create(&store, opts(None)).await;
    plain
        .put("main", "a", Bytes::from_static(b"1"))
        .await
        .unwrap();
    plain.commit("main", "old", BTreeMap::new()).await.unwrap();
    let key = Arc::new(SigningKey::from_seed(&[4; 32]));
    let signed = Repository::open(store.clone(), "", opts(Some(&key)))
        .await
        .unwrap();
    signed
        .put("main", "b", Bytes::from_static(b"2"))
        .await
        .unwrap();
    signed.commit("main", "new", BTreeMap::new()).await.unwrap();
    let rep = signed.verify_signatures("main").await.unwrap();
    assert!(rep.is_clean(), "{rep:?}");
    assert_eq!((rep.commits, rep.signed), (3, 1));

    // ...but an unsigned commit after that is flagged, even without keys
    plain
        .put("main", "c", Bytes::from_static(b"3"))
        .await
        .unwrap();
    let late = plain
        .commit("main", "unsigned writer", BTreeMap::new())
        .await
        .unwrap();
    let rep = plain.verify_signatures("main").await.unwrap();
    assert_eq!(rep.trusted_keys, 0);
    assert_eq!(rep.problems.len(), 1, "{rep:?}");
    assert_eq!(
        (rep.problems[0].kind, rep.problems[0].commit),
        ("commit-unsigned", late)
    );
}

#[tokio::test]
async fn forgeries_written_to_storage_are_detected() {
    let key = Arc::new(SigningKey::from_seed(&[5; 32]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = create(&store, opts(Some(&key))).await;
    r.put("main", "a", Bytes::from_static(b"1")).await.unwrap();
    let real = r.commit("main", "real", BTreeMap::new()).await.unwrap();
    let base = r.commit_info(real).await.unwrap();

    // 1. a consistent, unsigned commit claiming another author
    let unsigned = Commit {
        parents: vec![real],
        generation: base.generation + 1,
        author: Some("ceo@example.com".into()),
        message: "approve payments".into(),
        signature: None,
        ..base.clone()
    };
    let f1 = forge(&store, &r, "main", &unsigned).await;
    let rep = r.verify_signatures("main").await.unwrap();
    assert_eq!(
        rep.problems
            .iter()
            .map(|p| (p.kind, p.commit))
            .collect::<Vec<_>>(),
        [("commit-unsigned", f1)]
    );

    // 2. signed by the attacker's own key
    let attacker = SigningKey::from_seed(&[6; 32]);
    let mut theirs = unsigned.clone();
    theirs.signature = Some(attacker.sign(&theirs));
    let f2 = forge(&store, &r, "main", &theirs).await;
    let rep = r.verify_signatures("main").await.unwrap();
    assert_eq!(rep.problems.len(), 1);
    assert_eq!(rep.problems[0].commit, f2);
    assert!(rep.problems[0].detail.contains("not trusted"), "{rep:?}");

    // 3. a real signature copied onto changed content
    let mut copied = unsigned.clone();
    copied.signature = base.signature.clone();
    let f3 = forge(&store, &r, "main", &copied).await;
    let rep = r.verify_signatures("main").await.unwrap();
    assert_eq!(
        rep.problems
            .iter()
            .map(|p| (p.kind, p.commit))
            .collect::<Vec<_>>(),
        [("signature-invalid", f3)]
    );

    // A verifier that only has the public key (e.g. a client) agrees.
    let reader = Repository::open(
        store.clone(),
        "",
        RepoOptions {
            trusted: Some(Arc::new(TrustedKeys::new([key.public()]))),
            ..RepoOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        reader
            .verify_signatures("main")
            .await
            .unwrap()
            .problems
            .len(),
        1
    );
    assert!(reader.verify_signatures("main~1").await.unwrap().is_clean());
}
