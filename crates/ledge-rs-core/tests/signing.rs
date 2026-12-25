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
        ledge_rs_core::ExpectedHead::Any,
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

#[tokio::test]
async fn same_author_as_committer_normalizes_to_none_before_signing() {
    let key = Arc::new(SigningKey::from_seed(&[9; 32]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let r = create(&store, opts(Some(&key))).await;
    let as_same = r.with_identity("ci-bot", Some("ci-bot".into()));
    as_same
        .put("main", "a", Bytes::from_static(b"1"))
        .await
        .unwrap();
    let id = as_same
        .commit("main", "run", BTreeMap::new())
        .await
        .unwrap();
    let c = r.commit_info(id).await.unwrap();
    assert_eq!(c.committer, "ci-bot");
    assert_eq!(c.author, None);
    let stored_json = String::from_utf8(serde_json::to_vec(&c).unwrap()).unwrap();
    assert!(!stored_json.contains("\"author\""), "{stored_json}");
    assert_eq!(CommitId::of(stored_json.as_bytes()), id);
    assert!(r.verify_signatures("main").await.unwrap().is_clean());
}

/// Frozen byte-for-byte golden vectors for `FORMAT = 1` signed commits (#145).
///
/// Guards `Commit` field declaration order, `skip_serializing_if` predicates,
/// UTF-8 `BTreeMap` key ordering, `serde_json` string escaping, and the
/// `ledge-commit-v1\n` Ed25519 signature envelope against accidental drift.
#[test]
fn golden_format_v1_signed_commit_vectors() {
    use ledge_rs_core::{TreeId, Verification};

    let key = SigningKey::from_seed(&[0x42; 32]);
    assert_eq!(key.id(), "fef6dfa48b073924");
    let trusted = TrustedKeys::new([key.public()]);
    let tree = TreeId([0x11; 32]);
    let p1 = CommitId([0xaa; 32]);
    let p2 = CommitId([0xbb; 32]);

    // Vector 1: minimal root commit (author=None, metadata={} omitted).
    let mut minimal = Commit {
        format: 1,
        parents: vec![],
        tree,
        generation: 1,
        message: "Repository created".into(),
        committer: "ledge".into(),
        author: None,
        time_ms: 1_700_000_000_000,
        metadata: BTreeMap::new(),
        signature: None,
    };
    let unsigned_minimal = String::from_utf8(serde_json::to_vec(&minimal).unwrap()).unwrap();
    assert_eq!(
        unsigned_minimal,
        r#"{"format":1,"parents":[],"tree":"1111111111111111111111111111111111111111111111111111111111111111","generation":1,"message":"Repository created","committer":"ledge","time_ms":1700000000000}"#
    );
    minimal.signature = Some(key.sign(&minimal));
    let signed_minimal = serde_json::to_vec(&minimal).unwrap();
    assert_eq!(
        minimal.signature.as_ref().unwrap().sig,
        "icoegO6WToFmM1uv5ieqN-iD0hrOl7MgP_N5gZHYjhYMZUha8ul_88pE5Vb0xMsMYU-tvHGXC6MzCzNLV6gzDQ"
    );
    assert_eq!(
        CommitId::of(&signed_minimal).to_string(),
        "1737d20097cc87854a35b1a1caa4690791422f50d5629275edc8220079ecad11"
    );

    // Vector 2: merge commit with distinct author, sorted metadata, escapes, and UTF-8.
    let mut rich = Commit {
        format: 1,
        parents: vec![p1, p2],
        tree,
        generation: 42,
        message: "Merge \"feature\"\nline 2\\end".into(),
        committer: "ci-runner".into(),
        author: Some("Ada Lovelace <ada@example.com>".into()),
        time_ms: 1_700_000_123_456,
        metadata: BTreeMap::from([
            ("z".into(), "tab\tbell\u{0007}".into()),
            ("a".into(), "café 🚀".into()),
        ]),
        signature: None,
    };
    let unsigned_rich = String::from_utf8(serde_json::to_vec(&rich).unwrap()).unwrap();
    assert_eq!(
        unsigned_rich,
        "{\"format\":1,\"parents\":[\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"],\"tree\":\"1111111111111111111111111111111111111111111111111111111111111111\",\"generation\":42,\"message\":\"Merge \\\"feature\\\"\\nline 2\\\\end\",\"committer\":\"ci-runner\",\"author\":\"Ada Lovelace <ada@example.com>\",\"time_ms\":1700000123456,\"metadata\":{\"a\":\"café 🚀\",\"z\":\"tab\\tbell\\u0007\"}}"
    );
    rich.signature = Some(key.sign(&rich));
    let signed_rich = serde_json::to_vec(&rich).unwrap();
    assert_eq!(
        rich.signature.as_ref().unwrap().sig,
        "RrqzYEnlIyzWTHPPzKp0Z2dGyP-ifv0W3UEc3n8AeghBI3k7ZgELuz5rbdYeSbm_k4XvBE8LKSbSPeeQEfIaDg"
    );
    assert_eq!(
        CommitId::of(&signed_rich).to_string(),
        "16b8541bd1dae69ba927f0e2ec9b6f5417b544d1bb60bc7e37ec9cfbaf628fd6"
    );
    assert_eq!(
        trusted.verify(&minimal),
        Verification::Valid("fef6dfa48b073924".into())
    );
    assert_eq!(
        trusted.verify(&rich),
        Verification::Valid("fef6dfa48b073924".into())
    );
}
