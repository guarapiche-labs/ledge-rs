//! Audit events for ref moves (design 0012, #31): every op is reported once,
//! after it succeeds, with before/after, the identity, the request context
//! and the changed paths.
#![allow(clippy::too_many_lines)] // one story on purpose

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ledge_rs_core::{AuditContext, Catalog, MergeOptions, RefEvent, RefObserver, ResetScope};
use object_store::memory::InMemory;

#[derive(Debug, Default)]
struct Recorder(Mutex<Vec<RefEvent>>);

impl RefObserver for Recorder {
    fn ref_moved(&self, event: &RefEvent) {
        self.0.lock().unwrap().push(event.clone());
    }
}

impl Recorder {
    fn take(&self) -> Vec<RefEvent> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[tokio::test]
async fn every_ref_move_is_reported_with_context_and_paths() {
    let rec = Arc::new(Recorder::default());
    let catalog = Catalog::new(Arc::new(InMemory::new()), "").with_observer(rec.clone(), 2);
    let repo = catalog.create("lake", "main").await.unwrap();
    repo.set_protected_branches(vec![]).await.unwrap();
    rec.take(); // repository creation is not a ref move by a caller
    let ctx = AuditContext {
        request_id: Some("req-1".into()),
        principal_kind: Some("service".into()),
        admin: false,
    };
    let r = repo
        .with_identity("ci", Some("alice@example.com".into()))
        .with_context(ctx.clone());

    let base = r.create_branch("run", "main").await.unwrap();
    r.put("run", "a.csv", Bytes::from("1")).await.unwrap();
    let c1 = r.commit("run", "one", BTreeMap::new()).await.unwrap();
    let c2 = r
        .commit_changes(
            "run",
            BTreeMap::from([
                ("x".into(), Some(r.upload(Bytes::from("x")).await.unwrap())),
                ("y".into(), Some(r.upload(Bytes::from("y")).await.unwrap())),
                ("z".into(), Some(r.upload(Bytes::from("z")).await.unwrap())),
            ]),
            ledge_rs_core::ExpectedHead::Any,
            "three",
            BTreeMap::new(),
        )
        .await
        .unwrap();
    let m = r
        .merge("run", "main", &MergeOptions::default())
        .await
        .unwrap();
    let rv = r.revert("main", &c1.to_string(), None).await.unwrap();
    r.put("main", "dirty", Bytes::from("d")).await.unwrap();
    r.reset("main", ResetScope::All).await.unwrap();
    r.reset_hard("run", &base.to_string()).await.unwrap();
    r.create_tag("v1", "main").await.unwrap();
    r.delete_tag("v1").await.unwrap();
    r.delete_branch("run").await.unwrap();
    // failures are not events
    assert!(
        r.merge("main", "main", &MergeOptions::default())
            .await
            .is_err()
    );

    let events = rec.take();
    let ops: Vec<(&str, &str)> = events
        .iter()
        .map(|e| (e.reference.as_str(), e.op))
        .collect();
    assert_eq!(
        ops,
        [
            ("branch:run", "create"),
            ("branch:run", "commit"),
            ("branch:run", "commit"),
            ("branch:main", "merge"),
            ("branch:main", "revert"),
            ("branch:main", "reset"),
            ("branch:run", "reset-hard"),
            ("tag:v1", "create"),
            ("tag:v1", "delete"),
            ("branch:run", "delete"),
        ]
    );
    for e in &events {
        assert_eq!(e.repo, "lake");
        assert_eq!(e.committer, "ci");
        assert_eq!(e.author.as_deref(), Some("alice@example.com"));
        assert_eq!(e.context.as_ref(), Some(&ctx));
    }
    let [
        create,
        commit1,
        commit2,
        merge,
        revert,
        reset,
        hard,
        tag,
        untag,
        delete,
    ] = events.try_into().unwrap();
    assert_eq!((create.before, create.after), (None, Some(base)));
    assert_eq!((commit1.before, commit1.after), (Some(base), Some(c1)));
    assert_eq!(commit1.paths, Some(vec!["a.csv".to_string()]));
    // more paths than audit_max_paths (2): only the count
    assert_eq!(
        (commit2.paths, commit2.changed, commit2.paths_truncated),
        (None, Some(3), true)
    );
    assert_eq!(commit2.after, Some(c2));
    assert_eq!((merge.before, merge.after), (Some(base), Some(m)));
    assert_eq!(merge.changed, Some(4));
    assert_eq!(
        (revert.after, revert.paths),
        (Some(rv), Some(vec!["a.csv".to_string()]))
    );
    assert_eq!(reset.before, reset.after);
    assert_eq!((hard.before, hard.after), (Some(c2), Some(base)));
    assert_eq!((tag.before, untag.after), (None, None));
    assert_eq!(tag.after, untag.before);
    assert_eq!((delete.before, delete.after), (Some(base), None));

    // serialised shape (what the sinks write)
    let v = serde_json::to_value(&commit1).unwrap();
    assert_eq!(v["ref"], "branch:run");
    assert_eq!(v["context"]["request_id"], "req-1");
    assert!(v.get("paths_truncated").is_none());
}

/// #387: discarding the uncommitted changes to one path or a prefix is
/// reported, with the paths; discarding nothing is not.
#[tokio::test]
async fn resetting_a_path_or_a_prefix_is_reported_with_its_paths() {
    let rec = Arc::new(Recorder::default());
    let catalog = Catalog::new(Arc::new(InMemory::new()), "").with_observer(rec.clone(), 2);
    let r = catalog.create("lake", "main").await.unwrap();
    r.create_branch("dev", "main").await.unwrap();
    for p in ["a.csv", "b.csv", "tmp/1", "tmp/2", "tmp/3", "tmpfile"] {
        r.put("dev", p, Bytes::from_static(b"x")).await.unwrap();
    }
    let head = r.resolve("dev").await.unwrap();
    rec.take();

    r.reset("dev", ResetScope::Path("a.csv".into()))
        .await
        .unwrap();
    r.reset("dev", ResetScope::Path("a.csv".into()))
        .await
        .unwrap(); // nothing left
    r.reset("dev", ResetScope::Prefix("tmp/".into()))
        .await
        .unwrap();
    r.reset("dev", ResetScope::Prefix("none/".into()))
        .await
        .unwrap();

    let events = rec.take();
    assert_eq!(events.len(), 2, "{events:?}");
    for e in &events {
        assert_eq!((e.op, e.reference.as_str()), ("reset", "branch:dev"));
        assert_eq!((e.before, e.after), (Some(head), Some(head)));
    }
    assert_eq!(events[0].paths, Some(vec!["a.csv".to_string()]));
    // more paths than audit_max_paths (2): only the count
    assert_eq!((&events[1].paths, events[1].changed), (&None, Some(3)));
    let left: Vec<String> = r
        .uncommitted("dev")
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.path)
        .collect();
    assert_eq!(left, ["b.csv", "tmpfile"]);
}
