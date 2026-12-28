//! Filesystem operations (design 0006): metadata-only copy, move, recursive
//! delete, and one-directory listings.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_core::{
    CopyOptions, Error, GcOptions, Listing, RepoOptions, Repository, ResetScope, TreeConfig,
};
use object_store::memory::InMemory;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

/// Tiny leaves, so listings cross many leaves and skipping matters.
async fn repo_with(cfg: TreeConfig) -> Repository {
    let r = Repository::create(
        Arc::new(InMemory::new()),
        "",
        "main",
        cfg,
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

async fn repo() -> Repository {
    repo_with(TreeConfig {
        leaf_target: 4,
        inner_target: 4,
    })
    .await
}

fn b(s: &str) -> Bytes {
    Bytes::from(s.to_owned())
}

async fn read(r: &Repository, reference: &str, path: &str) -> Option<String> {
    r.get(reference, path)
        .await
        .unwrap()
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
}

async fn paths(r: &Repository, reference: &str) -> Vec<String> {
    r.list(reference, "")
        .await
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

/// Every page of a directory, as one sorted list (directories end in `/`).
async fn list_all(r: &Repository, reference: &str, prefix: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let Listing {
            entries,
            prefixes,
            next,
        } = r
            .list_dir(reference, prefix, after.as_deref(), limit)
            .await
            .unwrap();
        assert!(entries.len() + prefixes.len() <= limit);
        let mut page: Vec<String> = entries.into_iter().map(|(p, _)| p).collect();
        page.extend(prefixes);
        page.sort();
        out.extend(page);
        match next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    out
}

/// The same, computed naively from the full recursive listing.
fn model(all: &[String], prefix: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for p in all {
        if let Some(rest) = p.strip_prefix(prefix) {
            match rest.find('/') {
                Some(i) => out.insert(format!("{prefix}{}", &rest[..=i])),
                None => out.insert(p.clone()),
            };
        }
    }
    out.into_iter().collect()
}

#[tokio::test]
async fn list_dir_basics() {
    let r = repo().await;
    for p in ["a.txt", "b/1", "b/2", "b/c/3", "d/4", "e", "b0"] {
        r.put("main", p, b(p)).await.unwrap();
    }
    r.commit("main", "init", BTreeMap::new()).await.unwrap();
    let root = r.list_dir("main", "", None, 100).await.unwrap();
    let files: Vec<_> = root.entries.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(files, ["a.txt", "b0", "e"]);
    assert_eq!(root.prefixes, ["b/", "d/"]);
    assert_eq!(root.next, None);

    // the trailing slash is optional
    let b_dir = r.list_dir("main", "b", None, 100).await.unwrap();
    assert_eq!(b_dir.prefixes, ["b/c/"]);
    assert_eq!(b_dir.entries.len(), 2);
    assert_eq!(
        r.list_dir("main", "nope/", None, 10).await.unwrap(),
        Listing::default()
    );

    // paging: a directory cursor skips the whole directory
    let p1 = r.list_dir("main", "", None, 2).await.unwrap();
    assert_eq!(p1.next.as_deref(), Some("b/"));
    let p2 = r.list_dir("main", "", Some("b/"), 2).await.unwrap();
    let p2_files: Vec<_> = p2.entries.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(p2_files, ["b0"]);
    assert_eq!(p2.prefixes, ["d/"]);
}

/// Random trees, random staged changes, random page sizes: the listing
/// equals the naive one, on the branch (with staging) and on its commit.
#[tokio::test]
async fn list_dir_matches_model() {
    let mut rng = StdRng::seed_from_u64(98);
    let names = ["a", "b", "c", "a0", "a.b", "z"];
    for round in 0..12 {
        let r = repo().await;
        let mut all = BTreeSet::new();
        for _ in 0..rng.random_range(0..80) {
            let depth = rng.random_range(1..4);
            let p: Vec<&str> = (0..depth)
                .map(|_| names[rng.random_range(0..names.len())])
                .collect();
            all.insert(p.join("/"));
        }
        // `a` and `a/b` may coexist, as on S3.
        let changes: BTreeMap<String, Option<ledge_rs_core::Entry>> = {
            let mut m = BTreeMap::new();
            for p in &all {
                m.insert(p.clone(), Some(r.upload(b(p)).await.unwrap()));
            }
            m
        };
        if !changes.is_empty() {
            r.commit_changes(
                "main",
                changes,
                ledge_rs_core::ExpectedHead::Any,
                "init",
                BTreeMap::new(),
            )
            .await
            .unwrap();
        }
        // staged deletes (including whole directories) and puts
        let committed: Vec<String> = all.iter().cloned().collect();
        for p in &committed {
            if rng.random_bool(0.3) {
                r.delete("main", p).await.unwrap();
            }
        }
        for _ in 0..rng.random_range(0..10) {
            let p = format!(
                "{}/{}",
                names[rng.random_range(0..names.len())],
                names[rng.random_range(0..names.len())]
            );
            r.put("main", &p, b(&p)).await.unwrap();
        }
        let now = paths(&r, "main").await;
        let head = r.resolve("main").await.unwrap().to_string();
        let mut prefixes: BTreeSet<String> = BTreeSet::from([String::new()]);
        for p in now.iter().chain(&committed) {
            for (i, _) in p.match_indices('/') {
                prefixes.insert(p[..=i].to_owned());
            }
        }
        for prefix in &prefixes {
            for limit in [1, 2, 3, 7, 1000] {
                assert_eq!(
                    list_all(&r, "main", prefix, limit).await,
                    model(&now, prefix),
                    "round {round}, branch, prefix {prefix:?}, limit {limit}"
                );
                assert_eq!(
                    list_all(&r, &head, prefix, limit).await,
                    model(&committed, prefix),
                    "round {round}, commit, prefix {prefix:?}, limit {limit}"
                );
            }
        }
    }
}

#[tokio::test]
async fn copy_is_metadata_only() {
    let r = repo().await;
    let big = Bytes::from(vec![7u8; 4 << 20]);
    let e = r.put("main", "data/big.bin", big.clone()).await.unwrap();
    r.commit("main", "big", BTreeMap::new()).await.unwrap();
    let before = r.store().stats();
    let n = r
        .copy(
            "main",
            "data/big.bin",
            "copy/big.bin",
            &CopyOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(n, 1);
    let cost = r.store().stats() - before;
    assert!(cost.bytes_written < 4096, "no data copied: {cost}");
    let c = r.stat("main", "copy/big.bin").await.unwrap().unwrap();
    assert_eq!(c.address, e.address);
    assert!(c.same_as(&e));
    assert_eq!(r.get("main", "copy/big.bin").await.unwrap().unwrap(), big);
    // uncommitted until commit, like a put
    assert_eq!(r.uncommitted("main").await.unwrap().len(), 1);
    r.commit("main", "copy", BTreeMap::new()).await.unwrap();
    assert_eq!(r.get("main", "copy/big.bin").await.unwrap().unwrap(), big);
}

#[tokio::test]
async fn copy_recursive_from_another_ref() {
    let r = repo().await;
    for p in ["in/a", "in/sub/b", "inx"] {
        r.put("main", p, b(&format!("{p}@1"))).await.unwrap();
    }
    r.commit("main", "v1", BTreeMap::new()).await.unwrap();
    r.put("main", "in/a", b("in/a@2")).await.unwrap();
    r.put("main", "in/new", b("new")).await.unwrap(); // uncommitted: copied from main
    let n = r
        .copy(
            "main",
            "in",
            "out",
            &CopyOptions {
                recursive: true,
                ..CopyOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(n, 3, "in/a, in/new, in/sub/b; not inx");
    assert_eq!(read(&r, "main", "out/a").await.as_deref(), Some("in/a@2"));
    assert_eq!(read(&r, "main", "out/new").await.as_deref(), Some("new"));
    assert_eq!(
        read(&r, "main", "out/sub/b").await.as_deref(),
        Some("in/sub/b@1")
    );
    assert_eq!(read(&r, "main", "outx").await, None);

    // restore an old version from history
    r.commit("main", "v2", BTreeMap::new()).await.unwrap();
    let old = CopyOptions {
        source_ref: Some("main~1".into()),
        recursive: false,
    };
    r.copy("main", "in/a", "in/a", &old).await.unwrap_err(); // same path
    r.copy("main", "in/a", "restored/a", &old).await.unwrap();
    assert_eq!(
        read(&r, "main", "restored/a").await.as_deref(),
        Some("in/a@1")
    );
}

#[tokio::test]
async fn copy_errors() {
    let r = repo().await;
    r.put("main", "d/x", b("x")).await.unwrap();
    let rec = CopyOptions {
        recursive: true,
        ..CopyOptions::default()
    };
    let plain = CopyOptions::default();
    let e = r.copy("main", "d", "e", &plain).await.unwrap_err();
    assert!(
        matches!(&e, Error::NotFound(m) if m.contains("recursive")),
        "{e}"
    );
    assert!(matches!(
        r.copy("main", "missing", "e", &plain).await.unwrap_err(),
        Error::NotFound(_)
    ));
    assert!(matches!(
        r.copy("main", "missing/", "e/", &rec).await.unwrap_err(),
        Error::NotFound(_)
    ));
    assert!(matches!(
        r.copy("main", "d", "d/inner", &rec).await.unwrap_err(),
        Error::Invalid { .. }
    ));
    assert!(matches!(
        r.copy("main", "d/", "d", &rec).await.unwrap_err(),
        Error::Invalid { .. }
    ));
    assert!(matches!(
        r.copy("main", "d/x", "e/", &plain).await.unwrap_err(),
        Error::Invalid { .. }
    ));
    assert!(matches!(
        r.copy("nobranch", "d/x", "e", &plain).await.unwrap_err(),
        Error::NotFound(_)
    ));

    // protected branches refuse it, like any write
    r.set_protected_branches(vec!["main".into()]).await.unwrap();
    assert!(matches!(
        r.copy("main", "d/x", "e", &plain).await.unwrap_err(),
        Error::BranchProtected(_)
    ));
}

#[tokio::test]
async fn move_single_and_recursive() {
    let r = repo().await;
    for p in ["a/b/x", "a/b/b/y", "a/z", "keep"] {
        r.put("main", p, b(p)).await.unwrap();
    }
    r.commit("main", "init", BTreeMap::new()).await.unwrap();

    assert_eq!(r.rename("main", "keep", "kept", false).await.unwrap(), 1);
    assert_eq!(read(&r, "main", "keep").await, None);
    assert_eq!(read(&r, "main", "kept").await.as_deref(), Some("keep"));

    // `mv a/b/ a/`: a/b/b/y lands on a/b/y, which is also a source
    assert_eq!(r.rename("main", "a/b", "a", true).await.unwrap(), 2);
    let mut now = paths(&r, "main").await;
    now.sort();
    assert_eq!(now, ["a/b/y", "a/x", "a/z", "kept"]);
    assert_eq!(read(&r, "main", "a/b/y").await.as_deref(), Some("a/b/b/y"));
    assert_eq!(read(&r, "main", "a/x").await.as_deref(), Some("a/b/x"));

    // and it can be undone before committing
    r.reset("main", ResetScope::All).await.unwrap();
    assert_eq!(paths(&r, "main").await, ["a/b/b/y", "a/b/x", "a/z", "keep"]);
}

#[tokio::test]
async fn delete_prefix_includes_uncommitted() {
    let r = repo().await;
    for p in ["logs/1", "logs/2/a", "logsx", "other"] {
        r.put("main", p, b(p)).await.unwrap();
    }
    r.commit("main", "init", BTreeMap::new()).await.unwrap();
    r.put("main", "logs/3", b("3")).await.unwrap();
    assert_eq!(r.delete_prefix("main", "logs").await.unwrap(), 3);
    assert_eq!(paths(&r, "main").await, ["logsx", "other"]);
    assert_eq!(
        r.delete_prefix("main", "logs/").await.unwrap(),
        0,
        "idempotent"
    );
    assert!(matches!(
        r.delete_prefix("main", "").await.unwrap_err(),
        Error::Invalid { .. }
    ));
    r.commit("main", "rm", BTreeMap::new()).await.unwrap();
    assert_eq!(
        r.list_dir("main", "", None, 10).await.unwrap().prefixes,
        Vec::<String>::new(),
        "no empty directories"
    );
}

fn gc_now() -> GcOptions {
    GcOptions {
        grace: Duration::ZERO,
        dry_run: false,
    }
}

/// A copy of an old object keeps it alive after its original is gone.
#[tokio::test]
async fn gc_keeps_copied_data() {
    let r = repo_with(TreeConfig::default()).await;
    r.create_branch("tmp", "main").await.unwrap();
    r.put("tmp", "f", b("payload")).await.unwrap();
    r.commit("tmp", "f", BTreeMap::new()).await.unwrap();
    r.copy(
        "main",
        "f",
        "g",
        &CopyOptions {
            source_ref: Some("tmp".into()),
            recursive: false,
        },
    )
    .await
    .unwrap();
    r.delete_branch("tmp").await.unwrap();
    // staged copy only: still live
    assert_eq!(r.gc(gc_now()).await.unwrap().data_deleted, 0);
    r.commit("main", "g", BTreeMap::new()).await.unwrap();
    assert_eq!(r.gc(gc_now()).await.unwrap().data_deleted, 0);
    assert_eq!(read(&r, "main", "g").await.as_deref(), Some("payload"));
}

/// Copying from an unreachable commit whose data GC collected fails cleanly
/// instead of staging an entry that points at nothing.
#[tokio::test]
async fn copy_from_collected_commit_fails() {
    let r = repo_with(TreeConfig::default()).await;
    r.create_branch("tmp", "main").await.unwrap();
    r.put("tmp", "f", b("gone")).await.unwrap();
    let orphan = r.commit("tmp", "f", BTreeMap::new()).await.unwrap();
    r.delete_branch("tmp").await.unwrap();
    assert_eq!(r.gc(gc_now()).await.unwrap().data_deleted, 1);
    let e = r
        .copy(
            "main",
            "f",
            "g",
            &CopyOptions {
                source_ref: Some(orphan.to_string()),
                recursive: false,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&e, Error::NotFound(m) if m.contains("garbage-collected")),
        "{e}"
    );
    assert_eq!(r.uncommitted("main").await.unwrap().len(), 0);
}

/// #394: a directory moved or copied into its parent, with a directory of
/// the same name inside it: some sources are also destinations.
#[tokio::test]
async fn a_directory_moves_into_its_parent_over_its_own_paths() {
    let files = ["a/b/x", "a/b/b/x", "a/b/b/b/x", "a/b/y"];
    let after = |r: Repository| async move {
        let mut out = BTreeMap::new();
        for (p, _) in r.list("main", "").await.unwrap() {
            let body = r.get("main", &p).await.unwrap().unwrap();
            out.insert(p, String::from_utf8(body.to_vec()).unwrap());
        }
        out
    };
    let want = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(p, v)| ((*p).to_owned(), (*v).to_owned()))
            .collect()
    };
    for committed in [false, true] {
        for moving in [false, true] {
            let r = repo_with(TreeConfig::default()).await;
            for p in files {
                r.put("main", p, Bytes::from(p)).await.unwrap();
            }
            if committed {
                r.commit("main", "files", BTreeMap::new()).await.unwrap();
            }
            let n = if moving {
                r.rename("main", "a/b/", "a/", true).await
            } else {
                let opts = CopyOptions {
                    recursive: true,
                    ..CopyOptions::default()
                };
                r.copy("main", "a/b/", "a/", &opts).await
            };
            assert_eq!(n.unwrap(), 4, "moving {moving}, committed {committed}");
            let moved = [
                ("a/x", "a/b/x"),
                ("a/b/x", "a/b/b/x"),
                ("a/b/b/x", "a/b/b/b/x"),
                ("a/y", "a/b/y"),
            ];
            let mut expected = want(&moved);
            if !moving {
                // The copy keeps the sources it didn't overwrite.
                expected.extend(want(&[("a/b/b/b/x", "a/b/b/b/x"), ("a/b/y", "a/b/y")]));
            }
            assert_eq!(after(r).await, expected, "moving {moving}");
        }
    }
}
