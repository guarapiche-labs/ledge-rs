//! One behaviour suite, run unchanged against the embedded backend and
//! against `ledge-server` through the HTTP client (with and without auth).
//! If the two backends ever disagree, this fails.
#![allow(clippy::too_many_lines)] // one long story on purpose

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ledge_rs_client::{Client, Credentials};
use ledge_rs_core::{
    ByteRange, CopyOptions, DataCheck, Error, FsckOptions, GcOptions, MergeOptions, MergeStrategy,
    ObjectOptions, Repo, RepoOptions, Repository, ResetScope, TreeConfig,
};
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::{AppState, Catalog, router};
use object_store::memory::InMemory;
use object_store::{ObjectStore, ObjectStoreExt as _};

fn b(s: &'static str) -> Bytes {
    Bytes::from_static(s.as_bytes())
}

async fn suite(r: Arc<dyn Repo>) {
    let none = BTreeMap::new;
    // default protection
    assert_eq!(r.default_branch(), "main");
    assert_eq!(r.protected_branches().await.unwrap(), vec!["main"]);
    assert!(matches!(
        r.put("main", "x", b("1"), &ObjectOptions::default())
            .await
            .unwrap_err(),
        Error::BranchProtected(_)
    ));

    // run branch: staged writes, status, commit with author, metadata
    r.create_branch("run", "main").await.unwrap();
    let opts = ObjectOptions {
        content_type: Some("text/csv".into()),
        metadata: BTreeMap::from([("rows".into(), "2".into())]),
    };
    let e = r
        .put("run", "data/2026/a.csv", b("x,y\n1,2\n"), &opts)
        .await
        .unwrap();
    assert_eq!(e.size, 8);
    r.put("run", "data/b.csv", b("b"), &ObjectOptions::default())
        .await
        .unwrap();
    let status: HashSet<String> = r
        .uncommitted("run")
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.path)
        .collect();
    assert_eq!(
        status,
        HashSet::from(["data/2026/a.csv".to_string(), "data/b.csv".to_string()])
    );
    let c1 = r
        .commit(
            "run",
            "outputs",
            BTreeMap::from([("run".into(), "7".into())]),
            Some("alice@example.com".into()),
        )
        .await
        .unwrap();
    let info = r.commit_info(c1).await.unwrap();
    assert_eq!(
        (
            info.author.as_deref(),
            info.metadata.get("run").map(String::as_str)
        ),
        (Some("alice@example.com"), Some("7"))
    );
    assert!(matches!(
        r.commit("run", "again", none(), None).await.unwrap_err(),
        Error::NoChanges(_)
    ));

    // reads: get / stat / list / missing object vs missing ref
    assert_eq!(
        r.get("run", "data/2026/a.csv").await.unwrap().as_deref(),
        Some(&b"x,y\n1,2\n"[..])
    );
    let st = r.stat("run", "data/2026/a.csv").await.unwrap().unwrap();
    assert_eq!(
        (
            st.content_type.as_deref(),
            st.metadata.get("rows").map(String::as_str)
        ),
        (Some("text/csv"), Some("2"))
    );
    assert_eq!(r.get("run", "nope").await.unwrap(), None);
    // ranged reads (#118): the same bytes and errors on both backends
    {
        use ledge_rs_core::ByteRange::{Bounded, From, Suffix};
        let part = |range| {
            let r = r.clone();
            async move { r.get_range("run", "data/2026/a.csv", range).await }
        };
        assert_eq!(
            part(Bounded { start: 2, end: 5 }).await.unwrap().as_deref(),
            Some(&b"y\n1"[..])
        );
        assert_eq!(part(From(6)).await.unwrap().as_deref(), Some(&b"2\n"[..]));
        assert_eq!(
            part(Suffix(3)).await.unwrap().as_deref(),
            Some(&b",2\n"[..])
        );
        assert!(matches!(
            part(From(8)).await.unwrap_err(),
            Error::RangeNotSatisfiable { size: 8 }
        ));
        assert!(matches!(
            part(Bounded { start: 3, end: 3 }).await.unwrap_err(),
            Error::Invalid { .. }
        ));
        assert_eq!(r.get_range("run", "nope", From(0)).await.unwrap(), None);
    }
    assert_eq!(r.stat("run", "nope").await.unwrap(), None);
    assert!(matches!(
        r.get("no-such-branch", "x").await.unwrap_err(),
        Error::NotFound(_)
    ));
    let listed: Vec<String> = r
        .list("run", "data/")
        .await
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert_eq!(listed, vec!["data/2026/a.csv", "data/b.csv"]);

    // diff, merge, ref expressions, log
    assert_eq!(r.diff("main", "run").await.unwrap().len(), 2);
    let m = r
        .merge(
            "run",
            "main",
            &MergeOptions::default(),
            Some("bob@example.com".into()),
        )
        .await
        .unwrap();
    assert_eq!(r.resolve("main").await.unwrap(), m);
    assert_eq!(r.resolve("main^2").await.unwrap(), c1);
    assert_eq!(r.resolve(&c1.to_string()[..10]).await.unwrap(), c1);
    let log = r.log("main", 10).await.unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].0, m);
    assert_eq!(log[0].1.parents.len(), 2);
    // path history: first-parent, so the merge is what changed main's data/
    let path_log = r.history("main", "data/b.csv", 10).await.unwrap();
    assert_eq!(path_log.iter().map(|x| x.0).collect::<Vec<_>>(), vec![m]);
    let path_log = r.history("main^2", "data", 10).await.unwrap();
    assert_eq!(path_log[0].0, c1);
    assert_eq!(r.history("main", "nope/", 10).await.unwrap(), vec![]);
    assert!(matches!(
        r.merge("run", "main", &MergeOptions::default(), None)
            .await
            .unwrap_err(),
        Error::NothingToMerge(_)
    ));

    // conflicts are reported with their paths; strategies resolve them
    for name in ["a", "bb"] {
        r.create_branch(name, "main").await.unwrap();
        r.put(
            name,
            "data/b.csv",
            Bytes::from(name),
            &ObjectOptions::default(),
        )
        .await
        .unwrap();
        r.commit(name, name, none(), None).await.unwrap();
    }
    r.merge("a", "main", &MergeOptions::default(), None)
        .await
        .unwrap();
    match r
        .merge("bb", "main", &MergeOptions::default(), None)
        .await
        .unwrap_err()
    {
        Error::Conflict(paths) => assert_eq!(paths, vec!["data/b.csv"]),
        e => panic!("expected conflict, got {e}"),
    }
    let theirs = MergeOptions {
        strategy: MergeStrategy::SourceWins,
        ..MergeOptions::default()
    };
    r.merge("bb", "main", &theirs, None).await.unwrap();
    assert_eq!(
        r.get("main", "data/b.csv").await.unwrap().as_deref(),
        Some(&b"bb"[..])
    );

    // batch commit via upload + commit_changes
    r.create_branch("batch", "main").await.unwrap();
    let mut changes = BTreeMap::new();
    for i in 0..3 {
        changes.insert(
            format!("out/p{i}"),
            Some(
                r.upload(Bytes::from(i.to_string()), &ObjectOptions::default())
                    .await
                    .unwrap(),
            ),
        );
    }
    changes.insert("data/b.csv".into(), None);
    r.commit_changes("batch", changes, "batch", none(), None)
        .await
        .unwrap();
    assert_eq!(r.list("batch", "out/").await.unwrap().len(), 3);
    assert_eq!(r.get("batch", "data/b.csv").await.unwrap(), None);

    // reset, reset --hard, revert, delete
    r.put("batch", "tmp/1", b("t"), &ObjectOptions::default())
        .await
        .unwrap();
    r.put("batch", "keep/1", b("k"), &ObjectOptions::default())
        .await
        .unwrap();
    r.reset("batch", ResetScope::Prefix("tmp/".into()))
        .await
        .unwrap();
    assert_eq!(r.uncommitted("batch").await.unwrap().len(), 1);
    r.reset("batch", ResetScope::All).await.unwrap();
    assert_eq!(r.uncommitted("batch").await.unwrap().len(), 0);
    let before = r.resolve("batch~1").await.unwrap();
    assert_eq!(r.reset_hard("batch", "batch~1").await.unwrap(), before);
    r.delete("run", "data/b.csv").await.unwrap();
    r.commit("run", "rm", none(), None).await.unwrap();
    r.revert("run", "run", None, None).await.unwrap();
    assert!(r.get("run", "data/b.csv").await.unwrap().is_some());

    // filesystem operations (design 0006)
    let empty = r.log("main", 1000).await.unwrap().last().unwrap().0;
    r.create_branch("fs", &empty.to_string()).await.unwrap();
    for p in ["d/a", "d/sub/b", "d/sub/c", "top"] {
        r.put("fs", p, Bytes::from(p), &ObjectOptions::default())
            .await
            .unwrap();
    }
    r.commit("fs", "fs", none(), None).await.unwrap();
    let root = r.list_dir("fs", "", None, 100).await.unwrap();
    assert_eq!(root.prefixes, ["d/"]);
    assert_eq!(root.entries.len(), 1);
    let d = r.list_dir("fs", "d", None, 1).await.unwrap();
    assert_eq!(
        (d.entries.len(), d.prefixes.len(), d.next.as_deref()),
        (1, 0, Some("d/a"))
    );
    let d2 = r.list_dir("fs", "d/", d.next.as_deref(), 1).await.unwrap();
    assert_eq!(
        (d2.prefixes.clone(), d2.next),
        (vec!["d/sub/".to_owned()], None)
    );
    let rec = CopyOptions {
        recursive: true,
        ..CopyOptions::default()
    };
    assert_eq!(r.copy("fs", "d", "e", &rec).await.unwrap(), 3);
    assert_eq!(
        r.get("fs", "e/sub/b").await.unwrap().unwrap(),
        Bytes::from("d/sub/b")
    );
    let old = CopyOptions {
        source_ref: Some("fs".into()),
        recursive: false,
    };
    r.copy("run", "top", "from-fs", &old).await.unwrap();
    assert_eq!(r.rename("fs", "top", "moved", false).await.unwrap(), 1);
    assert_eq!(r.get("fs", "top").await.unwrap(), None);
    assert_eq!(r.delete_prefix("fs", "d/sub").await.unwrap(), 2);
    assert_eq!(r.delete_prefix("fs", "d/sub").await.unwrap(), 0);
    assert!(matches!(
        r.copy("fs", "d", "x", &CopyOptions::default())
            .await
            .unwrap_err(),
        Error::NotFound(_)
    ));
    assert!(matches!(
        r.delete_prefix("fs", "").await.unwrap_err(),
        Error::Invalid { .. }
    ));
    assert!(matches!(
        r.copy("main", "x", "y", &old).await.unwrap_err(),
        Error::BranchProtected(_)
    ));
    let mut paths: Vec<String> = r
        .list("fs", "")
        .await
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    paths.sort();
    assert_eq!(paths, ["d/a", "e/a", "e/sub/b", "e/sub/c", "moved"]);
    r.reset("run", ResetScope::Path("from-fs".into()))
        .await
        .unwrap();

    // tags and branches
    r.create_tag("v1", "main").await.unwrap();
    let main_now = r.resolve("main").await.unwrap();
    assert_eq!(r.tags().await.unwrap(), vec![("v1".to_string(), main_now)]);
    r.delete_tag("v1").await.unwrap();
    assert_eq!(r.tags().await.unwrap(), vec![]);
    assert!(r.branches().await.unwrap().contains(&"run".to_string()));
    r.delete_branch("a").await.unwrap();
    assert!(matches!(
        r.delete_branch("main").await.unwrap_err(),
        Error::BranchProtected(_)
    ));
    assert!(matches!(
        r.create_branch("run", "main").await.unwrap_err(),
        Error::AlreadyExists(_)
    ));

    // settings and gc
    r.set_protected_branches(vec!["main".into(), "release-*".into()])
        .await
        .unwrap();
    assert_eq!(
        r.protected_branches().await.unwrap(),
        vec!["main", "release-*"]
    );
    let rep = r
        .gc(GcOptions {
            grace: Duration::ZERO,
            dry_run: true,
        })
        .await
        .unwrap();
    assert!(rep.dry_run && rep.commits > 0);
    let check = r
        .fsck(&FsckOptions {
            verify_data: DataCheck::All,
        })
        .await
        .unwrap();
    assert!(check.is_clean(), "{check:?}");
    assert!(check.commits > 0 && check.data_verified > 0);
    let sigs = r.verify_signatures("main").await.unwrap();
    assert!(sigs.is_clean() && sigs.commits > 1, "{sigs:?}");

    streaming(&*r).await;
    ahead_and_behind(&*r).await;
    compaction(&*r).await;
    ref_store(r).await;
}

/// Design 0026 (#39): compact sealed staging tokens, keep reads/status/commit
/// identical, and ensure reset of a path drops the compacted change.
async fn compaction(r: &dyn Repo) {
    r.create_branch("compact-test", "main").await.unwrap();
    r.put(
        "compact-test",
        "compact/a.txt",
        b("one"),
        &ObjectOptions::default(),
    )
    .await
    .unwrap();
    r.put(
        "compact-test",
        "compact/b.txt",
        b("two"),
        &ObjectOptions::default(),
    )
    .await
    .unwrap();
    r.compact("compact-test").await.unwrap();
    assert_eq!(
        r.get("compact-test", "compact/a.txt").await.unwrap(),
        Some(b("one"))
    );
    assert_eq!(r.uncommitted("compact-test").await.unwrap().len(), 2);
    r.reset("compact-test", ResetScope::Path("compact/a.txt".into()))
        .await
        .unwrap();
    assert_eq!(r.get("compact-test", "compact/a.txt").await.unwrap(), None);
    let listed: Vec<String> = r
        .list("compact-test", "compact/")
        .await
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert_eq!(listed, vec!["compact/b.txt".to_string()]);
    r.commit("compact-test", "after compact", BTreeMap::new(), None)
        .await
        .unwrap();
    assert_eq!(r.stat("compact-test", "compact/a.txt").await.unwrap(), None);
    assert_eq!(
        r.get("compact-test", "compact/b.txt").await.unwrap(),
        Some(b("two"))
    );
    r.delete_branch("compact-test").await.unwrap();
}

/// Streaming reads and writes (#146): a body above the 8 MiB single-PUT
/// limit (multipart), sent in chunks, read back whole and by range.
/// Design 0022: counts through merges, a limit that never hides the merge
/// base, and a merge in each direction.
async fn ahead_and_behind(r: &dyn Repo) {
    let commit = |branch: &'static str, n: usize| async move {
        for i in 0..n {
            let path = format!("rel/{branch}-{i}-{}", r.resolve(branch).await.unwrap());
            let body = Bytes::from(path.clone());
            r.put(branch, &path, body, &ObjectOptions::default())
                .await
                .unwrap();
            r.commit(branch, "c", BTreeMap::new(), None).await.unwrap();
        }
        r.resolve(branch).await.unwrap()
    };
    let counts = |a: &'static str, b: &'static str, limit: usize| async move {
        let c = r.ahead_behind(a, b, limit).await.unwrap();
        assert_eq!(r.merge_base(a, b).await.unwrap(), c.merge_base, "{a} {b}");
        (c.ahead, c.behind, c.capped, c.merge_base)
    };
    let base = r.create_branch("rel-a", "main").await.unwrap();
    r.create_branch("rel-b", "main").await.unwrap();
    assert_eq!(
        counts("rel-a", "rel-b", 10).await,
        (0, 0, false, Some(base))
    );
    commit("rel-a", 3).await;
    let b = commit("rel-b", 2).await;
    assert_eq!(
        counts("rel-a", "rel-b", 10).await,
        (3, 2, false, Some(base))
    );
    assert_eq!(
        counts("rel-b", "rel-a", 10).await,
        (2, 3, false, Some(base))
    );
    assert_eq!(counts("rel-a", "rel-b", 1).await, (1, 1, true, Some(base)));
    assert_eq!(counts("rel-a", "rel-b", 2).await, (2, 2, true, Some(base)));
    // b into a: a has all of b, and one merge commit of its own.
    r.merge("rel-b", "rel-a", &MergeOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(counts("rel-a", "rel-b", 10).await, (4, 0, false, Some(b)));
    // and back: b has all of a.
    r.merge("rel-a", "rel-b", &MergeOptions::default(), None)
        .await
        .unwrap();
    let a = r.resolve("rel-a").await.unwrap();
    assert_eq!(counts("rel-a", "rel-b", 10).await, (0, 1, false, Some(a)));
    assert!(matches!(
        r.ahead_behind("rel-a", "nope", 1).await.unwrap_err(),
        Error::NotFound(_)
    ));
    r.delete_branch("rel-a").await.unwrap();
    r.delete_branch("rel-b").await.unwrap();
}

async fn streaming(r: &dyn Repo) {
    use futures::{StreamExt as _, TryStreamExt as _};

    async fn collect(s: ledge_rs_core::ByteStream) -> Vec<u8> {
        s.try_fold(Vec::new(), |mut v, c| async move {
            v.extend_from_slice(&c);
            Ok(v)
        })
        .await
        .unwrap()
    }
    let data: Vec<u8> = (0..(9u32 << 20)).map(|i| (i % 251) as u8).collect();
    let chunks: Vec<std::io::Result<Bytes>> = data
        .chunks(1 << 20)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    r.create_branch("stream", "main").await.unwrap();
    let opts = ObjectOptions {
        content_type: Some("application/x-test".into()),
        metadata: BTreeMap::new(),
    };
    let e = r
        .put_stream(
            "stream",
            "big.bin",
            futures::stream::iter(chunks).boxed(),
            &opts,
        )
        .await
        .unwrap();
    assert_eq!(e.size, data.len() as u64);
    assert_eq!(e.checksum, blake3::hash(&data).to_hex().to_string());

    let (got, s) = r.read_stream("stream", "big.bin").await.unwrap().unwrap();
    assert_eq!(got, e);
    assert_eq!(collect(s).await, data);
    assert!(r.read_stream("stream", "nope").await.unwrap().is_none());

    let (got, range, s) = r
        .read_range(
            "stream",
            "big.bin",
            ByteRange::Bounded { start: 10, end: 20 },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!((got, range.clone()), (e.clone(), 10..20));
    assert_eq!(collect(s).await, &data[10..20]);
    let (_, range, s) = r
        .read_range("stream", "big.bin", ByteRange::Suffix(5))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(range, data.len() as u64 - 5..data.len() as u64);
    assert_eq!(collect(s).await, &data[data.len() - 5..]);
    assert!(matches!(
        r.read_range("stream", "big.bin", ByteRange::From(data.len() as u64))
            .await
            .err(),
        Some(Error::RangeNotSatisfiable { size }) if size == data.len() as u64
    ));
    assert!(
        r.read_range("stream", "nope", ByteRange::From(0))
            .await
            .unwrap()
            .is_none()
    );

    let up = r
        .upload_stream(
            futures::stream::iter([Ok(b("up")), Ok(b("load"))]).boxed(),
            &ObjectOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(up.size, 6);
    r.commit_changes(
        "stream",
        BTreeMap::from([("up.txt".into(), Some(up))]),
        "streamed upload",
        BTreeMap::new(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        r.get("stream", "up.txt").await.unwrap().unwrap(),
        b("upload")
    );
}

/// `RefStore` adapter (#55) behaves identically on embedded and remote backends.
async fn ref_store(r: Arc<dyn Repo>) {
    use ledge_rs_core::RefStore;
    use object_store::path::Path as ObjPath;
    use object_store::{MultipartUpload, ObjectStoreExt};

    r.create_branch("adapter", "main").await.unwrap();
    let rw = RefStore::writable(r.clone(), "adapter");
    let p1 = ObjPath::from("dir/one.txt");
    let p2 = ObjPath::from("dir/two.txt");
    let p3 = ObjPath::from("dir/three.txt");
    let mp = ObjPath::from("dir/joined.bin");

    rw.put(&p1, Bytes::from_static(b"0123456789").into())
        .await
        .unwrap();
    rw.copy(&p1, &p2).await.unwrap();
    rw.rename(&p2, &p3).await.unwrap();
    assert!(matches!(
        rw.get(&p2).await,
        Err(object_store::Error::NotFound { .. })
    ));

    let mut upload = rw.put_multipart(&mp).await.unwrap();
    let parts = [
        upload.put_part(Bytes::from_static(b"aa").into()),
        upload.put_part(Bytes::from_static(b"bb").into()),
        upload.put_part(Bytes::from_static(b"cc").into()),
    ];
    futures::future::try_join_all(parts).await.unwrap();
    upload.complete().await.unwrap();
    assert_eq!(
        rw.get(&mp).await.unwrap().bytes().await.unwrap().as_ref(),
        b"aabbcc"
    );

    let ranges = rw.get_ranges(&p1, &[1..4, 7..10]).await.unwrap();
    assert_eq!(ranges[0].as_ref(), b"123");
    assert_eq!(ranges[1].as_ref(), b"789");

    let listed = rw
        .list_with_delimiter(Some(&ObjPath::from("dir")))
        .await
        .unwrap();
    assert_eq!(
        listed
            .objects
            .iter()
            .map(|m| m.location.clone())
            .collect::<Vec<_>>(),
        vec![mp.clone(), p1.clone(), p3.clone()]
    );

    let c = r
        .commit("adapter", "ref store commit", BTreeMap::new(), None)
        .await
        .unwrap();
    let ro = RefStore::read_only(r.clone(), "adapter").await.unwrap();
    let pinned = RefStore::at_commit(r.clone(), c);
    let live = RefStore::following(r.clone(), "adapter");
    assert_eq!(ro.reference(), c.to_string());
    assert!(matches!(
        pinned.put(&p1, Bytes::from_static(b"x").into()).await,
        Err(object_store::Error::NotSupported { .. })
    ));
    assert_eq!(
        ro.get(&p1).await.unwrap().bytes().await.unwrap().as_ref(),
        b"0123456789"
    );
    rw.delete(&p3).await.unwrap();
    // Both `read_only` (resolved at open) and `at_commit` stay pinned to `c`.
    assert_eq!(
        ro.get(&p3).await.unwrap().bytes().await.unwrap().as_ref(),
        b"0123456789"
    );
    assert_eq!(
        pinned
            .get(&p3)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        b"0123456789"
    );
    assert!(matches!(
        live.get(&p3).await,
        Err(object_store::Error::NotFound { .. })
    ));
}

#[tokio::test]
async fn embedded_backend() {
    let r = Repository::create(
        Arc::new(InMemory::new()),
        "r",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    suite(Arc::new(r)).await;
}

async fn serve(store: Arc<dyn ObjectStore>, auth: AuthMode) -> String {
    let state = Arc::new(AppState {
        catalog: Catalog::new(store, "lake"),
        auth,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn remote_backend_without_auth() {
    let url = serve(Arc::new(InMemory::new()), AuthMode::None).await;
    let client = Client::new(&url, Credentials::None).unwrap();
    let r = client.create_repo("conformance", "main").await.unwrap();
    suite(Arc::new(r)).await;
    assert_eq!(client.list_repos().await.unwrap(), vec!["conformance"]);
}

async fn serve_with_mock_bucket(store: Arc<dyn ObjectStore>) -> String {
    use axum::Router;
    use axum::body::Body;
    use axum::extract::{Path as AxumPath, State};
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use ledge_rs_server::audit::{Audit, AuditConfig};
    use ledge_rs_server::direct_reads::DirectReads;
    use ledge_rs_server::limits::BodyLimits;
    use ledge_rs_server::router_with_direct_reads;
    use object_store::path::Path;
    use object_store::signer::{Method as SignMethod, Signer, Url};

    #[derive(Debug)]
    struct LocalSigner(String);

    #[async_trait::async_trait]
    impl Signer for LocalSigner {
        async fn signed_url(
            &self,
            _method: SignMethod,
            path: &Path,
            _expires_in: Duration,
        ) -> object_store::Result<Url> {
            Ok(Url::parse(&format!("{}/{}", self.0, path.as_ref())).unwrap())
        }
    }

    async fn bucket_get(
        State(s): State<Arc<dyn ObjectStore>>,
        AxumPath(key): AxumPath<String>,
        headers: axum::http::HeaderMap,
    ) -> Response {
        let Ok(obj) = s.get(&Path::from(key)).await else {
            return (StatusCode::NOT_FOUND, "missing").into_response();
        };
        let data = obj.bytes().await.unwrap();
        if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
            && let Some(spec) = range.strip_prefix("bytes=")
            && let Some((a, b)) = spec.split_once('-')
        {
            let len = data.len();
            let (start, end) = match (a.is_empty(), b.is_empty()) {
                (true, false) => {
                    let n: usize = b.parse().unwrap();
                    if n == 0 {
                        return (
                            StatusCode::RANGE_NOT_SATISFIABLE,
                            [(header::CONTENT_RANGE, format!("bytes */{len}"))],
                        )
                            .into_response();
                    }
                    (len.saturating_sub(n), len)
                }
                (false, true) => (a.parse().unwrap(), len),
                (false, false) => {
                    let s: usize = a.parse().unwrap();
                    let e: usize = b.parse::<usize>().unwrap().saturating_add(1).min(len);
                    (s, e)
                }
                _ => (0, len),
            };
            if start >= len {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{len}"))],
                )
                    .into_response();
            }
            let slice = data.slice(start..end);
            let mut resp = (StatusCode::PARTIAL_CONTENT, Body::from(slice)).into_response();
            resp.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {start}-{}/{len}", end - 1)).unwrap(),
            );
            return resp;
        }
        (StatusCode::OK, Body::from(data)).into_response()
    }

    let bucket_app = Router::new()
        .route("/{*key}", get(bucket_get))
        .with_state(store.clone());
    let bl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let baddr = bl.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(bl, bucket_app).await.unwrap() });

    let state = Arc::new(AppState {
        catalog: Catalog::new(store, "lake"),
        auth: AuthMode::None,
    });
    let direct = Arc::new(DirectReads {
        enabled: true,
        ttl: Duration::from_mins(15),
        allow_plain: false,
        signer: Some(Arc::new(LocalSigner(format!("http://{baddr}")))),
        plain_base: None,
    });
    let app = router_with_direct_reads(
        state,
        Arc::new(Audit::from_config(AuditConfig::default())),
        BodyLimits::default(),
        None,
        direct,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn remote_backend_direct_reads_modes() {
    use ledge_rs_client::DirectReadMode;

    for (mode, name) in [
        (DirectReadMode::Always, "direct-always"),
        (DirectReadMode::Auto, "direct-auto"),
        (DirectReadMode::Never, "direct-never"),
    ] {
        let url = serve_with_mock_bucket(Arc::new(InMemory::new())).await;
        let client = Client::new(&url, Credentials::None)
            .unwrap()
            .with_direct_reads(mode);
        let r = client.create_repo(name, "main").await.unwrap();
        suite(Arc::new(r)).await;
    }
}

#[tokio::test]
async fn remote_backend_with_access_key() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let principals = PrincipalStore::new(store.clone(), "lake");
    principals
        .bootstrap_admin("admin", "LKADMINCONFORMANCE01", "conformance-admin-secret")
        .await
        .unwrap();
    let auth = Authenticator::new(principals, None, HashSet::new());
    let url = serve(store, AuthMode::Enforced(Arc::new(auth))).await;

    let anon = Client::new(&url, Credentials::None).unwrap();
    assert!(matches!(
        anon.list_repos().await.unwrap_err(),
        Error::Unauthenticated(_)
    ));
    let admin = Client::new(
        &url,
        Credentials::AccessKey {
            access_key_id: "LKADMINCONFORMANCE01".into(),
            secret: "conformance-admin-secret".into(),
        },
    )
    .unwrap();
    assert_eq!(admin.whoami().await.unwrap()["name"], "admin");
    let r = admin.create_repo("secured", "main").await.unwrap();
    suite(Arc::new(r)).await;
    // the committer is the authenticated principal, not something the client chose
    let head = admin
        .repo("secured")
        .await
        .unwrap()
        .log("main", 1)
        .await
        .unwrap();
    assert_eq!(head[0].1.committer, "admin");
}

/// The same failures read the same on both backends: the client restores the
/// core error from the server's problem, without repeating its wording (#80).
#[tokio::test]
async fn error_messages_match() {
    async fn messages(r: Arc<dyn Repo>) -> Vec<String> {
        let none = BTreeMap::new;
        let put = |branch: &'static str, path: &'static str| {
            let r = r.clone();
            async move { r.put(branch, path, b("1"), &ObjectOptions::default()).await }
        };
        r.create_branch("dev", "main").await.unwrap();
        r.create_branch("clean", "main").await.unwrap();
        r.create_branch("src", "main").await.unwrap();
        put("src", "s").await.unwrap();
        r.commit("src", "s", none(), None).await.unwrap();
        put("dev", "d").await.unwrap(); // dev stays dirty
        let errors = vec![
            r.get("no-such-branch", "x").await.unwrap_err(),
            r.create_branch("dev", "main").await.unwrap_err(),
            put("main", "x").await.unwrap_err(),
            r.commit("clean", "nothing", none(), None)
                .await
                .unwrap_err(),
            r.merge("src", "dev", &MergeOptions::default(), None)
                .await
                .unwrap_err(),
            r.merge("main", "clean", &MergeOptions::default(), None)
                .await
                .unwrap_err(),
            r.resolve("main~9").await.unwrap_err(),
            put("dev", "/abs").await.unwrap_err(),
            r.create_branch("Bad Name", "main").await.unwrap_err(),
        ];
        errors.iter().map(ToString::to_string).collect()
    }
    let embedded = Repository::create(
        Arc::new(InMemory::new()),
        "r",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    let local = messages(Arc::new(embedded)).await;
    let url = serve(Arc::new(InMemory::new()), AuthMode::None).await;
    let remote = Client::new(&url, Credentials::None)
        .unwrap()
        .create_repo("errors", "main")
        .await
        .unwrap();
    let remote = messages(Arc::new(remote)).await;
    assert_eq!(local, remote, "embedded vs remote");
}
