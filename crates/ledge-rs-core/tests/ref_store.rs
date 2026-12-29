//! Integration tests for [`RefStore`] against an embedded [`Repository`].
#![allow(clippy::too_many_lines)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, future, stream};
use ledge_rs_core::{GcOptions, RefStore, RepoOptions, Repository, TreeConfig};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    Attribute, Attributes, CopyMode, CopyOptions, Error, GetOptions, GetRange, MultipartUpload,
    ObjectStore, ObjectStoreExt, PutMode, PutMultipartOptions, PutOptions, PutPayload,
    RenameOptions, RenameTargetMode, UpdateVersion,
};

async fn new_repo() -> Arc<Repository> {
    let mem = Arc::new(InMemory::new());
    Arc::new(
        Repository::create(
            mem,
            "repo",
            "main",
            TreeConfig::default(),
            RepoOptions::default(),
        )
        .await
        .unwrap(),
    )
}

async fn new_repo_with_branch(branch: &str) -> Arc<Repository> {
    let repo = new_repo().await;
    repo.create_branch(branch, "main").await.unwrap();
    repo
}

#[tokio::test]
async fn read_only_rejects_all_mutations() {
    let repo = new_repo_with_branch("feat").await;
    let c0 = repo.resolve("feat").await.unwrap();
    let store = RefStore::read_only(repo.clone(), "feat").await.unwrap();
    assert!(!store.is_writable());
    assert_eq!(store.reference(), c0.to_string());
    assert_eq!(store.to_string(), format!("RefStore({c0})"));

    assert!(matches!(
        RefStore::read_only(repo.clone(), "no-such-ref").await,
        Err(ledge_rs_core::Error::NotFound(_))
    ));

    let live = RefStore::following(repo, "feat");
    assert!(!live.is_writable());
    assert_eq!(live.reference(), "feat");
    assert_eq!(live.to_string(), "RefStore(feat, following)");

    let p = Path::from("a.txt");
    let p2 = Path::from("b.txt");
    for ro in [&store, &live] {
        assert!(matches!(
            ro.put(&p, Bytes::from_static(b"hi").into()).await,
            Err(Error::NotSupported { .. })
        ));
        assert!(matches!(
            ro.put_multipart(&p).await,
            Err(Error::NotSupported { .. })
        ));
        assert!(matches!(
            ro.delete(&p).await,
            Err(Error::NotSupported { .. })
        ));
        let dels: Vec<_> = ro
            .delete_stream(stream::iter([Ok(p.clone())]).boxed())
            .collect()
            .await;
        assert!(matches!(dels.as_slice(), [Err(Error::NotSupported { .. })]));
        assert!(matches!(
            ro.copy(&p, &p2).await,
            Err(Error::NotSupported { .. })
        ));
        assert!(matches!(
            ro.rename(&p, &p2).await,
            Err(Error::NotSupported { .. })
        ));
    }
}

#[tokio::test]
async fn read_only_and_at_commit_isolation() {
    let repo = new_repo_with_branch("feat").await;
    let rw = RefStore::writable(repo.clone(), "feat");
    assert!(rw.is_writable());
    assert_eq!(rw.to_string(), "RefStore(feat, rw)");

    let p = Path::from("data.txt");
    rw.put(&p, Bytes::from_static(b"v1").into()).await.unwrap();
    let c1 = repo.commit("feat", "v1", BTreeMap::new()).await.unwrap();

    // Stage an uncommitted file before opening `read_only`: the pinned view must exclude it.
    let pre_staged = Path::from("pre-staged.txt");
    rw.put(&pre_staged, Bytes::from_static(b"uncommitted").into())
        .await
        .unwrap();

    let ro = RefStore::read_only(repo.clone(), "feat").await.unwrap();
    let pinned = RefStore::at_commit(repo.clone(), c1);
    let live = RefStore::following(repo.clone(), "feat");
    assert_eq!(ro.reference(), c1.to_string());
    assert_eq!(pinned.reference(), c1.to_string());
    assert!(!ro.is_writable());
    assert!(!pinned.is_writable());
    assert!(matches!(
        ro.get(&pre_staged).await,
        Err(Error::NotFound { .. })
    ));
    assert_eq!(
        live.get(&pre_staged)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        b"uncommitted"
    );

    rw.put(&p, Bytes::from_static(b"v2").into()).await.unwrap();
    repo.commit("feat", "v2", BTreeMap::new()).await.unwrap();

    // `read_only` resolved and pinned at open, matching `at_commit`.
    assert_eq!(
        ro.get(&p).await.unwrap().bytes().await.unwrap().as_ref(),
        b"v1"
    );
    assert_eq!(
        pinned
            .get(&p)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        b"v1"
    );
    // `following` tracks new commits and uncommitted changes.
    assert_eq!(
        live.get(&p).await.unwrap().bytes().await.unwrap().as_ref(),
        b"v2"
    );

    rw.put(&p, Bytes::from_static(b"v3").into()).await.unwrap();
    assert_eq!(
        ro.get(&p).await.unwrap().bytes().await.unwrap().as_ref(),
        b"v1"
    );
    assert_eq!(
        live.get(&p).await.unwrap().bytes().await.unwrap().as_ref(),
        b"v3"
    );
}

#[tokio::test]
async fn get_head_ranges_and_preconditions() {
    let repo = new_repo_with_branch("feat").await;
    let store = RefStore::writable(repo.clone(), "feat");

    let p = Path::from("notes/sample.txt");
    let mut attrs = Attributes::new();
    attrs.insert(Attribute::ContentType, "text/plain".into());
    attrs.insert(Attribute::Metadata("owner".into()), "alice".into());
    let put_res = store
        .put_opts(
            &p,
            Bytes::from_static(b"0123456789abcdef").into(),
            PutOptions {
                attributes: attrs,
                ..PutOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(put_res.e_tag.is_some());

    // Empty file for Suffix edge cases.
    let empty = Path::from("empty.bin");
    store.put(&empty, Bytes::new().into()).await.unwrap();

    // head + attributes round-trip.
    let head = store.head(&p).await.unwrap();
    assert_eq!(head.size, 16);
    assert_eq!(head.e_tag, put_res.e_tag);
    assert!(head.version.is_none());

    let head_res = store
        .get_opts(
            &p,
            GetOptions {
                head: true,
                range: Some(GetRange::Bounded(2..6)),
                ..GetOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(head_res.range, 2..6);
    assert_eq!(
        head_res.attributes.get(&Attribute::ContentType),
        Some(&"text/plain".into())
    );
    assert_eq!(
        head_res
            .attributes
            .get(&Attribute::Metadata("owner".into())),
        Some(&"alice".into())
    );
    let head_chunks: Vec<_> = head_res.into_stream().collect().await;
    assert_eq!(head_chunks.len(), 0);

    // Range variants.
    let bounded = store
        .get_opts(
            &p,
            GetOptions {
                range: Some(GetRange::Bounded(4..8)),
                ..GetOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(bounded.range, 4..8);
    assert_eq!(bounded.bytes().await.unwrap().as_ref(), b"4567");

    let offset = store
        .get_opts(
            &p,
            GetOptions {
                range: Some(GetRange::Offset(12)),
                ..GetOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(offset.range, 12..16);
    assert_eq!(offset.bytes().await.unwrap().as_ref(), b"cdef");

    let suffix = store
        .get_opts(
            &p,
            GetOptions {
                range: Some(GetRange::Suffix(3)),
                ..GetOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(suffix.range, 13..16);
    assert_eq!(suffix.bytes().await.unwrap().as_ref(), b"def");

    let suffix_zero = store
        .get_opts(
            &p,
            GetOptions {
                range: Some(GetRange::Suffix(0)),
                ..GetOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(suffix_zero.range, 16..16);
    assert!(suffix_zero.bytes().await.unwrap().is_empty());

    let empty_suffix = store
        .get_opts(
            &empty,
            GetOptions {
                range: Some(GetRange::Suffix(5)),
                ..GetOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(empty_suffix.range, 0..0);
    assert!(empty_suffix.bytes().await.unwrap().is_empty());

    // Invalid and out-of-bounds ranges.
    assert!(matches!(
        store
            .get_opts(
                &p,
                GetOptions {
                    range: Some(GetRange::Bounded(3..3)),
                    ..GetOptions::default()
                }
            )
            .await,
        Err(Error::Generic { .. })
    ));
    assert!(matches!(
        store
            .get_opts(
                &p,
                GetOptions {
                    range: Some(GetRange::Offset(100)),
                    ..GetOptions::default()
                }
            )
            .await,
        Err(Error::Generic { .. })
    ));

    // get_ranges with > RANGE_CONCURRENCY (8) ranges preserves exact order.
    let ranges: Vec<_> = (0u64..16).map(|i| i..(i + 1)).collect();
    let got = store.get_ranges(&p, &ranges).await.unwrap();
    assert_eq!(got.len(), 16);
    let expected = b"0123456789abcdef";
    for (i, chunk) in got.iter().enumerate() {
        assert_eq!(chunk.as_ref(), &expected[i..=i]);
    }
    assert_eq!(
        store.get_ranges(&p, &[]).await.unwrap(),
        Vec::<Bytes>::new()
    );
    assert!(matches!(
        store.get_ranges(&Path::from("missing"), &[]).await,
        Err(Error::NotFound { .. })
    ));

    // Preconditions and version rejection.
    let etag = head.e_tag.clone().unwrap();
    assert!(
        store
            .get_opts(
                &p,
                GetOptions {
                    if_match: Some(etag.clone()),
                    ..GetOptions::default()
                }
            )
            .await
            .is_ok()
    );
    assert!(matches!(
        store
            .get_opts(
                &p,
                GetOptions {
                    if_match: Some("wrong".into()),
                    ..GetOptions::default()
                }
            )
            .await,
        Err(Error::Precondition { .. })
    ));
    assert!(matches!(
        store
            .get_opts(
                &p,
                GetOptions {
                    if_none_match: Some(etag),
                    ..GetOptions::default()
                }
            )
            .await,
        Err(Error::NotModified { .. })
    ));
    assert!(
        store
            .get_opts(
                &p,
                GetOptions {
                    if_none_match: Some("other".into()),
                    ..GetOptions::default()
                }
            )
            .await
            .is_ok()
    );
    assert!(matches!(
        store
            .get_opts(
                &p,
                GetOptions {
                    if_unmodified_since: Some(
                        (SystemTime::from(head.last_modified) - Duration::from_secs(3600)).into(),
                    ),
                    ..GetOptions::default()
                }
            )
            .await,
        Err(Error::Precondition { .. })
    ));
    assert!(matches!(
        store
            .get_opts(
                &p,
                GetOptions {
                    if_modified_since: Some(head.last_modified),
                    ..GetOptions::default()
                }
            )
            .await,
        Err(Error::NotModified { .. })
    ));
    assert!(matches!(
        store
            .get_opts(
                &p,
                GetOptions {
                    version: Some("v1".into()),
                    ..GetOptions::default()
                }
            )
            .await,
        Err(Error::NotSupported { .. })
    ));

    // Missing object and empty path.
    assert!(matches!(
        store.get(&Path::from("no/such")).await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        store.get(&Path::from("")).await,
        Err(Error::Generic { .. })
    ));
}

#[tokio::test]
async fn collected_commit_surfaces_as_not_found() {
    let repo = new_repo_with_branch("ephemeral").await;
    repo.set_recovery_window(0).await.unwrap(); // gc may collect at once
    let rw = RefStore::writable(repo.clone(), "ephemeral");
    let p = Path::from("gone.txt");
    rw.put(&p, Bytes::from_static(b"temporary").into())
        .await
        .unwrap();
    let cid = repo
        .commit("ephemeral", "temp", BTreeMap::new())
        .await
        .unwrap();
    repo.delete_branch("ephemeral").await.unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;
    repo.gc(GcOptions {
        grace: Duration::ZERO,
        dry_run: false,
    })
    .await
    .unwrap();

    let pinned = RefStore::at_commit(repo, cid);
    assert!(matches!(pinned.get(&p).await, Err(Error::NotFound { .. })));
}

/// Listings are fetched a page at a time (1,000 entries): one longer than
/// two pages is complete, in order, and can start anywhere.
#[tokio::test]
async fn a_listing_longer_than_a_page_is_complete() {
    let repo = new_repo_with_branch("many").await;
    let e = repo.upload(Bytes::from_static(b"x")).await.unwrap();
    let files: BTreeMap<String, _> = (0..2500)
        .map(|i| (format!("d/{i:04}"), Some(e.clone())))
        .collect();
    let id = repo
        .commit_changes("many", files, "many", BTreeMap::new())
        .await
        .unwrap();
    repo.put("many", "d/0999x", Bytes::from_static(b"y"))
        .await
        .unwrap(); // staged, right at a page's end
    repo.delete("many", "d/2000").await.unwrap();
    let names = async |s: &RefStore, after: Option<&str>| -> Vec<String> {
        let prefix = Path::from("d");
        let list = match after {
            Some(a) => s.list_with_offset(Some(&prefix), &Path::from(a)),
            None => s.list(Some(&prefix)),
        };
        list.map_ok(|m| m.location.to_string())
            .try_collect()
            .await
            .unwrap()
    };
    let pinned = RefStore::at_commit(repo.clone(), id);
    let all = names(&pinned, None).await;
    assert_eq!(
        all,
        (0..2500).map(|i| format!("d/{i:04}")).collect::<Vec<_>>()
    );
    assert_eq!(names(&pinned, Some("d/1700")).await, all[1701..]);
    let branch = names(&RefStore::following(repo, "many"), None).await;
    assert_eq!(branch.len(), 2500);
    assert!(branch.is_sorted());
    assert_eq!(branch[1000], "d/0999x");
}

#[tokio::test]
async fn list_directory_boundaries_offset_and_delimiter() {
    let repo = new_repo_with_branch("feat").await;
    let store = RefStore::writable(repo, "feat");

    let p1 = Path::from("foo/x.json");
    let p2 = Path::from("foo.bar/y.json");
    let p3 = Path::from("foo/sub/z.json");
    let p4 = Path::from("top.txt");
    for p in [&p1, &p2, &p3, &p4] {
        store.put(p, Bytes::from_static(b"d").into()).await.unwrap();
    }

    // Root listing (None and "/").
    let all: Vec<Path> = store
        .list(None)
        .map_ok(|m| m.location)
        .try_collect()
        .await
        .unwrap();
    assert_eq!(all, vec![p2.clone(), p3.clone(), p1.clone(), p4.clone()]);
    let all_root: Vec<Path> = store
        .list(Some(&Path::from("/")))
        .map_ok(|m| m.location)
        .try_collect()
        .await
        .unwrap();
    assert_eq!(all_root, all);

    // Prefix "foo" must NOT match "foo.bar/y.json", and listing a file path is empty.
    let under_foo: Vec<Path> = store
        .list(Some(&Path::from("foo")))
        .map_ok(|m| m.location)
        .try_collect()
        .await
        .unwrap();
    assert_eq!(under_foo, vec![p3.clone(), p1.clone()]);
    let at_file: Vec<Path> = store
        .list(Some(&p1))
        .map_ok(|m| m.location)
        .try_collect()
        .await
        .unwrap();
    assert_eq!(at_file, Vec::<Path>::new());

    // list_with_offset is strictly exclusive.
    let after_p3: Vec<Path> = store
        .list_with_offset(None, &p3)
        .map_ok(|m| m.location)
        .try_collect()
        .await
        .unwrap();
    assert_eq!(after_p3, vec![p1.clone(), p4.clone()]);

    // list_with_delimiter separates direct objects and common_prefixes.
    let root_delim = store.list_with_delimiter(None).await.unwrap();
    assert_eq!(
        root_delim
            .objects
            .iter()
            .map(|m| m.location.clone())
            .collect::<Vec<_>>(),
        vec![p4]
    );
    assert_eq!(
        root_delim.common_prefixes,
        vec![Path::from("foo"), Path::from("foo.bar")]
    );

    let foo_delim = store
        .list_with_delimiter(Some(&Path::from("foo")))
        .await
        .unwrap();
    assert_eq!(
        foo_delim
            .objects
            .iter()
            .map(|m| m.location.clone())
            .collect::<Vec<_>>(),
        vec![p1]
    );
    assert_eq!(foo_delim.common_prefixes, vec![Path::from("foo/sub")]);
}

#[tokio::test]
async fn list_with_delimiter_paginates_past_page_size() {
    let repo = new_repo_with_branch("many").await;
    let store = RefStore::writable(repo, "many");

    // Insert 1,050 files into one directory (> LIST_DIR_PAGE_SIZE = 1,000).
    let count = 1050usize;
    let payload = Bytes::from_static(b"1");
    let futs = (0..count).map(|i| {
        let store = store.clone();
        let p = Path::from(format!("dir/f{i:04}.txt"));
        let payload = payload.clone();
        async move { store.put(&p, payload.into()).await }
    });
    stream::iter(futs)
        .buffer_unordered(32)
        .try_for_each(|_| future::ready(Ok(())))
        .await
        .unwrap();

    let res = store
        .list_with_delimiter(Some(&Path::from("dir")))
        .await
        .unwrap();
    assert_eq!(res.objects.len(), count);
    assert_eq!(res.common_prefixes, Vec::<Path>::new());
    assert_eq!(res.objects[0].location, Path::from("dir/f0000.txt"));
    assert_eq!(res.objects[count - 1].location, Path::from("dir/f1049.txt"));
}

#[tokio::test]
async fn writable_staging_put_copy_rename_delete() {
    let repo = new_repo_with_branch("feat").await;
    let base = repo.resolve("feat").await.unwrap();
    let store = RefStore::writable(repo.clone(), "feat");
    let base_store = RefStore::at_commit(repo.clone(), base);

    // Multi-chunk PutPayload.
    let p_a = Path::from("a.txt");
    let multi =
        PutPayload::from_iter([Bytes::from_static(b"hello "), Bytes::from_static(b"world")]);
    store.put(&p_a, multi).await.unwrap();
    assert_eq!(
        store
            .get(&p_a)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        b"hello world"
    );

    // Still uncommitted; pinned base commit does not see it.
    assert_ne!(repo.uncommitted("feat").await.unwrap(), vec![]);
    assert!(matches!(
        base_store.get(&p_a).await,
        Err(Error::NotFound { .. })
    ));

    // copy + self-copy + missing source.
    let p_b = Path::from("b.txt");
    store.copy(&p_a, &p_b).await.unwrap();
    store.copy(&p_a, &p_a).await.unwrap();
    assert!(matches!(
        store.copy(&Path::from("nope"), &p_b).await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        store.copy(&Path::from("nope"), &Path::from("nope")).await,
        Err(Error::NotFound { .. })
    ));
    assert_eq!(
        store
            .get(&p_b)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        b"hello world"
    );

    // rename + self-rename.
    let p_c = Path::from("c.txt");
    store.rename(&p_b, &p_c).await.unwrap();
    store.rename(&p_c, &p_c).await.unwrap();
    assert!(matches!(store.get(&p_b).await, Err(Error::NotFound { .. })));
    assert_eq!(
        store
            .get(&p_c)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        b"hello world"
    );

    // delete.
    store.delete(&p_c).await.unwrap();
    assert!(matches!(store.get(&p_c).await, Err(Error::NotFound { .. })));

    // Unsupported conditional write modes and unsupported attributes.
    assert!(matches!(
        store
            .put_opts(
                &p_a,
                Bytes::from_static(b"x").into(),
                PutOptions {
                    mode: PutMode::Create,
                    ..PutOptions::default()
                }
            )
            .await,
        Err(Error::NotSupported { .. })
    ));
    assert!(matches!(
        store
            .put_opts(
                &p_a,
                Bytes::from_static(b"x").into(),
                PutOptions {
                    mode: PutMode::Update(UpdateVersion {
                        e_tag: Some("abc".into()),
                        version: None,
                    }),
                    ..PutOptions::default()
                }
            )
            .await,
        Err(Error::NotSupported { .. })
    ));
    let mut bad_attrs = Attributes::new();
    bad_attrs.insert(Attribute::CacheControl, "no-store".into());
    assert!(matches!(
        store
            .put_opts(
                &p_a,
                Bytes::from_static(b"x").into(),
                PutOptions {
                    attributes: bad_attrs,
                    ..PutOptions::default()
                }
            )
            .await,
        Err(Error::NotSupported { .. })
    ));
    assert!(matches!(
        store
            .copy_opts(
                &p_a,
                &p_b,
                CopyOptions {
                    mode: CopyMode::Create,
                    ..CopyOptions::default()
                }
            )
            .await,
        Err(Error::NotSupported { .. })
    ));
    assert!(matches!(
        store
            .rename_opts(
                &p_a,
                &p_b,
                RenameOptions {
                    target_mode: RenameTargetMode::Create,
                    ..RenameOptions::default()
                }
            )
            .await,
        Err(Error::NotSupported { .. })
    ));

    // Commit explicitly and verify clean state.
    let c = repo
        .commit("feat", "staged via RefStore", BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(repo.uncommitted("feat").await.unwrap(), vec![]);
    let committed = RefStore::at_commit(repo, c);
    assert_eq!(
        committed
            .get(&p_a)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        b"hello world"
    );
}

#[tokio::test]
async fn multipart_upload_parallel_order_abort_and_drop() {
    let repo = new_repo_with_branch("mp").await;
    let store = RefStore::writable(repo, "mp");

    // Parallel parts must concatenate in put_part call order and stay invisible until complete.
    let loc = Path::from("joined.bin");
    let mut attrs = Attributes::new();
    attrs.insert(Attribute::ContentType, "application/octet-stream".into());
    let mut upload = store
        .put_multipart_opts(
            &loc,
            PutMultipartOptions {
                attributes: attrs,
                ..PutMultipartOptions::default()
            },
        )
        .await
        .unwrap();

    let parts = [
        Bytes::from_static(b"part-0|"),
        Bytes::from_static(b"part-1|"),
        Bytes::from_static(b"part-2|"),
        Bytes::from_static(b"part-3|"),
        Bytes::from_static(b"part-4"),
    ];
    let futs: Vec<_> = parts
        .iter()
        .map(|b| upload.put_part(PutPayload::from_bytes(b.clone())))
        .collect();
    // Object must not exist before complete().
    assert!(matches!(
        store.head(&loc).await,
        Err(Error::NotFound { .. })
    ));
    future::try_join_all(futs).await.unwrap();
    assert!(matches!(
        store.head(&loc).await,
        Err(Error::NotFound { .. })
    ));

    let res = upload.complete().await.unwrap();
    assert!(res.e_tag.is_some());
    let got = store.get(&loc).await.unwrap();
    assert_eq!(
        got.attributes.get(&Attribute::ContentType),
        Some(&"application/octet-stream".into())
    );
    assert_eq!(
        got.bytes().await.unwrap().as_ref(),
        b"part-0|part-1|part-2|part-3|part-4"
    );

    // Abort leaves no staged object.
    let aborted = Path::from("aborted.bin");
    let mut up_abort = store.put_multipart(&aborted).await.unwrap();
    up_abort
        .put_part(Bytes::from_static(b"partial").into())
        .await
        .unwrap();
    up_abort.abort().await.unwrap();
    assert!(matches!(
        store.head(&aborted).await,
        Err(Error::NotFound { .. })
    ));

    // Drop without complete() leaves no staged object.
    let dropped = Path::from("dropped.bin");
    {
        let mut up_drop = store.put_multipart(&dropped).await.unwrap();
        up_drop
            .put_part(Bytes::from_static(b"dangling").into())
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(matches!(
        store.head(&dropped).await,
        Err(Error::NotFound { .. })
    ));

    // Zero-part complete() writes an empty object.
    let zero = Path::from("zero.bin");
    let mut up_zero = store.put_multipart(&zero).await.unwrap();
    up_zero.complete().await.unwrap();
    assert_eq!(store.head(&zero).await.unwrap().size, 0);

    // Calling put_part/complete after complete() returns an error.
    assert!(
        up_zero
            .put_part(Bytes::from_static(b"late").into())
            .await
            .is_err()
    );
    assert!(up_zero.complete().await.is_err());

    // Regression test: abort() must not deadlock when an unpolled UploadPart future is still alive.
    let unpolled = Path::from("unpolled-abort.bin");
    let mut up_unpolled = store.put_multipart(&unpolled).await.unwrap();
    let _held_part = up_unpolled.put_part(Bytes::from_static(b"never-polled").into());
    tokio::time::timeout(Duration::from_secs(2), up_unpolled.abort())
        .await
        .expect("abort() deadlocked with unpolled UploadPart alive")
        .unwrap();
    assert!(matches!(
        store.head(&unpolled).await,
        Err(Error::NotFound { .. })
    ));

    // Dropping an unpolled UploadPart fails complete() and leaves no staged object.
    let dropped_part = Path::from("dropped-part.bin");
    let mut up_dropped_part = store.put_multipart(&dropped_part).await.unwrap();
    drop(up_dropped_part.put_part(Bytes::from_static(b"lost").into()));
    assert!(up_dropped_part.complete().await.is_err());
    assert!(matches!(
        store.head(&dropped_part).await,
        Err(Error::NotFound { .. })
    ));
}
