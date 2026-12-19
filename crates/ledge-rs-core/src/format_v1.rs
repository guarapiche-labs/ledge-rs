//! `FORMAT = 1` golden fixture (ADR 0010, #154).
//!
//! `tests/fixtures/format-v1/` is a small repository written by an early
//! `FORMAT = 1` build and checked in: branches, tags, a multi-level tree, a
//! merge, signed commits with an author and metadata, deletions, and
//! uncommitted changes. Every later build must open, read, diff, `fsck` and
//! verify it, and must re-encode its commits and tree nodes to the **same
//! bytes**. If this test fails, the change breaks repositories that already
//! exist: it needs `format = 2` and an ADR, not a fixture update.
//!
//! Regenerate the fixture (only when deliberately creating a new one):
//! `LEDGE_REGEN_FORMAT_V1=1 cargo test -p ledge-rs-core --lib format_v1 -- --ignored`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use serde_json::{Value, json};

use crate::model::{Commit, RepoConfig};
use crate::tree::Node;
use crate::{
    CommitId, DataCheck, FsckOptions, LocalStore, MergeOptions, ObjectOptions, RepoOptions,
    Repository, SigningKey, TreeConfig, TreeId, TrustedKeys,
};

/// Store root inside the fixture directory.
const ROOT: &str = "repo";
const SEED: [u8; 32] = [7; 32];

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format-v1")
}

fn opts() -> RepoOptions {
    RepoOptions {
        committer: "fixture@ledge".into(),
        signer: Some(Arc::new(SigningKey::from_seed(&SEED))),
        ..RepoOptions::default()
    }
}

fn csv(i: usize) -> Bytes {
    Bytes::from(format!("id,value\n{i},{}\n", i * i))
}

const REFS: [&str; 5] = ["main", "feature", "dev", "staged", "v1"];

/// Everything the golden test compares, computed from a repository.
async fn snapshot(r: &Repository) -> Value {
    let mut refs = serde_json::Map::new();
    for name in REFS {
        let files: BTreeMap<String, String> = r
            .list(name, "")
            .await
            .unwrap()
            .into_iter()
            .map(|(p, e)| (p, e.checksum))
            .collect();
        let head = r.resolve(name).await.unwrap().to_string();
        refs.insert(name.into(), json!({ "head": head, "files": files }));
    }
    let log: Vec<String> = r
        .log("main", 100)
        .await
        .unwrap()
        .iter()
        .map(|(id, _)| id.to_string())
        .collect();
    let diff: Vec<(String, &str)> = r
        .diff("v1", "main")
        .await
        .unwrap()
        .into_iter()
        .map(|c| {
            let kind = match (&c.left, &c.right) {
                (None, Some(_)) => "added",
                (Some(_), None) => "removed",
                _ => "changed",
            };
            (c.path, kind)
        })
        .collect();
    json!({ "refs": refs, "log_main": log, "diff_v1_main": diff })
}

/// Writes the fixture. Ids and times differ on every run, so only run this
/// to create a new fixture on purpose.
#[tokio::test]
#[ignore = "regenerates the checked-in fixture"]
async fn regenerate() {
    if std::env::var_os("LEDGE_REGEN_FORMAT_V1").is_none() {
        return;
    }
    let dir = fixture_dir();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let r = Repository::create(
        LocalStore::arc(&dir).unwrap(),
        ROOT,
        "main",
        TreeConfig {
            leaf_target: 4,
            inner_target: 4,
        },
        opts(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec!["release-*".into()])
        .await
        .unwrap();

    for i in 0..48 {
        r.put("main", &format!("data/part-{i:03}.csv"), csv(i))
            .await
            .unwrap();
    }
    let readme = ObjectOptions {
        content_type: Some("text/markdown".into()),
        metadata: BTreeMap::from([("owner".into(), "data-team".into())]),
    };
    r.put_with("main", "README.md", Bytes::from("# Golden\n"), &readme)
        .await
        .unwrap();
    r.commit("main", "load", BTreeMap::from([("run".into(), "0".into())]))
        .await
        .unwrap();
    r.create_tag("v1", "main").await.unwrap();

    r.create_branch("feature", "main").await.unwrap();
    let alice = r.with_identity("fixture@ledge", Some("alice@example.com".into()));
    alice
        .put("feature", "data/part-100.csv", csv(100))
        .await
        .unwrap();
    alice
        .put("feature", "data/part-001.csv", csv(1001))
        .await
        .unwrap();
    alice.delete("feature", "data/part-002.csv").await.unwrap();
    alice
        .put("feature", "unicode/ñandú ü.txt", Bytes::from("ü\n"))
        .await
        .unwrap();
    alice
        .commit(
            "feature",
            "feature work",
            BTreeMap::from([
                ("run".into(), "1".into()),
                ("quote".into(), "a\"b\\c".into()),
            ]),
        )
        .await
        .unwrap();
    r.merge("feature", "main", &MergeOptions::default())
        .await
        .unwrap();

    r.create_branch("dev", "main").await.unwrap();
    r.put("dev", "dev/notes.txt", Bytes::from("dev\n"))
        .await
        .unwrap();
    r.commit("dev", "dev notes", BTreeMap::new()).await.unwrap();

    r.create_branch("staged", "main").await.unwrap();
    r.put("staged", "staged/new.txt", Bytes::from("new\n"))
        .await
        .unwrap();
    r.delete("staged", "data/part-003.csv").await.unwrap();

    let expected = snapshot(&r).await;
    std::fs::write(
        dir.join("expected.json"),
        serde_json::to_string_pretty(&expected).unwrap() + "\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("trusted.pem"),
        SigningKey::from_seed(&SEED).public().to_pem(),
    )
    .unwrap();
    let _ = std::fs::remove_file(dir.join(".ledge-cas.lock"));
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), target).unwrap();
        }
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[tokio::test]
async fn golden_repository_reads_identically() {
    let src = fixture_dir();
    let tmp = tempfile::tempdir().unwrap();
    copy_dir(&src, tmp.path()); // never touch the checked-in copy
    let trusted = Arc::new(
        TrustedKeys::from_pem_bundle(&std::fs::read_to_string(src.join("trusted.pem")).unwrap())
            .unwrap(),
    );
    let r = Repository::open(
        LocalStore::arc(tmp.path()).unwrap(),
        ROOT,
        RepoOptions {
            trusted: Some(trusted),
            ..RepoOptions::default()
        },
    )
    .await
    .unwrap();

    // refs, listings (with uncommitted changes), history and diff
    let expected: Value =
        serde_json::from_str(&std::fs::read_to_string(src.join("expected.json")).unwrap()).unwrap();
    assert_eq!(snapshot(&r).await, expected);
    assert_eq!(r.config().default_branch, "main");
    assert_eq!(r.protected_branches().await.unwrap(), vec!["release-*"]);

    // object bytes and metadata
    assert_eq!(
        r.get("main", "data/part-001.csv").await.unwrap().unwrap(),
        csv(1001)
    );
    assert_eq!(
        r.get("main", "unicode/ñandú ü.txt").await.unwrap().unwrap(),
        Bytes::from("ü\n")
    );
    let readme = r.stat("v1", "README.md").await.unwrap().unwrap();
    assert_eq!(readme.content_type.as_deref(), Some("text/markdown"));
    assert_eq!(readme.metadata["owner"], "data-team");
    assert!(r.get("main", "data/part-002.csv").await.unwrap().is_none());

    // the merge and the authored commit survive with their fields
    let log = r.log("main", 100).await.unwrap();
    assert!(log.iter().any(|(_, c)| c.parents.len() == 2));
    let feature = r
        .commit_info(r.resolve("feature").await.unwrap())
        .await
        .unwrap();
    assert_eq!(feature.author.as_deref(), Some("alice@example.com"));
    assert_eq!(feature.metadata["quote"], "a\"b\\c");

    // integrity and signatures
    let fsck = r
        .fsck(&FsckOptions {
            verify_data: DataCheck::All,
        })
        .await
        .unwrap();
    assert!(fsck.is_clean(), "{fsck:?}");
    assert!(fsck.staged_records > 0 && fsck.data_verified > 0);
    for name in ["main", "dev", "v1"] {
        let sigs = r.verify_signatures(name).await.unwrap();
        assert!(
            sigs.is_clean() && sigs.verified == sigs.commits,
            "{name}: {sigs:?}"
        );
    }
}

/// Re-encoding every stored commit, node and `repo.json` gives the stored
/// bytes back, and every id is the hash of those bytes.
#[test]
fn golden_bytes_reencode_identically() {
    let root = fixture_dir().join(ROOT).join("_ledge");
    let cfg_bytes = std::fs::read(root.join("repo.json")).unwrap();
    let cfg: RepoConfig = serde_json::from_slice(&cfg_bytes).unwrap();
    assert_eq!(cfg.format, 1);
    assert_eq!(serde_json::to_vec(&cfg).unwrap(), cfg_bytes, "repo.json");

    let commits = files_under(&root.join("commits"));
    assert_eq!(commits.len(), 5); // created, load, feature work, merge, dev notes
    for p in &commits {
        let bytes = std::fs::read(p).unwrap();
        let id = CommitId::of(&bytes);
        assert_eq!(id.to_string(), p.file_name().unwrap().to_str().unwrap());
        let c: Commit = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(c.format, 1);
        assert!(c.signature.is_some(), "{}", p.display());
        assert_eq!(serde_json::to_vec(&c).unwrap(), bytes, "{}", p.display());
    }

    let nodes = files_under(&root.join("nodes"));
    let mut inner = 0;
    for p in &nodes {
        let bytes = std::fs::read(p).unwrap();
        assert_eq!(
            TreeId::of(&bytes).to_string(),
            p.file_name().unwrap().to_str().unwrap()
        );
        let node = Node::decode(&bytes, &p.display().to_string()).unwrap();
        if matches!(node, Node::Inner { .. }) {
            inner += 1;
        }
        assert_eq!(node.encode(), bytes, "{}", p.display());
    }
    assert!(inner > 0, "the fixture needs a multi-level tree");
}
