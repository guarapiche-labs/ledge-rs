//! Every error's message (#348). `ledge-rs-client` turns the server's
//! `detail` back into the same error by stripping these prefixes and
//! suffixes (#80), so a change here must change the client too: this test
//! fails first.

use ledge_rs_core::{CommitId, Error};

#[test]
fn messages_are_stable() {
    let id: CommitId = "ab".repeat(32).parse().unwrap();
    let cases: Vec<(Error, String)> = vec![
        (Error::NotFound("ref x".into()), "not found: ref x".into()),
        (
            Error::AlreadyExists("branch dev".into()),
            "already exists: branch dev".into(),
        ),
        (
            Error::Invalid {
                what: "branch name".into(),
                value: "a b".into(),
            },
            "invalid branch name: \"a b\"".into(),
        ),
        (
            Error::ConcurrentUpdate("main".into()),
            "branch main was updated concurrently; retry".into(),
        ),
        (
            Error::NoChanges("main".into()),
            "no changes to commit on branch main".into(),
        ),
        (
            Error::NothingToMerge("dev".into()),
            "nothing to merge: dev".into(),
        ),
        (
            Error::DestinationDirty {
                branch: "main".into(),
                paths: vec!["a.csv".into()],
            },
            "branch main has uncommitted changes: a.csv (commit or reset them first)".into(),
        ),
        (
            Error::BranchProtected("main".into()),
            "branch main is protected: it accepts only merges".into(),
        ),
        (
            Error::Unauthenticated("bad key".into()),
            "unauthenticated: bad key".into(),
        ),
        (
            Error::Forbidden("writer".into()),
            "forbidden: writer".into(),
        ),
        (
            Error::RangeNotSatisfiable { size: 10 },
            "range not satisfiable: the object is 10 bytes".into(),
        ),
        (
            Error::Remote {
                status: 502,
                kind: "storage-error".into(),
                detail: "down".into(),
            },
            "ledge service error (502): down".into(),
        ),
        (
            Error::Corrupt {
                key: "_ledge/repo.json".into(),
                reason: "bad json".into(),
            },
            "corrupt metadata at _ledge/repo.json: bad json".into(),
        ),
        (
            Error::Conflict(vec!["a".into(), "b".into()]),
            "merge conflict on 2 path(s): a, b".into(),
        ),
        (
            Error::Conflict((1..=7).map(|i| format!("p{i}")).collect()),
            "merge conflict on 7 path(s): p1, p2, p3, p4, p5, ...".into(),
        ),
        (
            Error::CommitCollected(id),
            format!("commit {id} was garbage-collected: some of its data was deleted"),
        ),
        (
            Error::Io(std::io::Error::other("reset")),
            "reading upload stream: reset".into(),
        ),
    ];
    for (err, want) in cases {
        assert_eq!(err.to_string(), want, "{err:?}");
    }
    let store = Error::from(object_store::Error::Generic {
        store: "S3",
        source: "timeout".into(),
    });
    assert!(store.to_string().starts_with("object store: "), "{store}");
}
