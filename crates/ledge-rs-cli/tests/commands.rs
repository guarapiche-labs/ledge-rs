//! The `ledge` commands `cli.rs` covers only in part (#348): branches, tags
//! and protection in both output modes, `fsck` and `gc` as text, and
//! `ledge access` with every way of naming the server, as admin and not.

mod common;

use common::{Repo, Server, ledge_as, stderr, stdout};

#[test]
fn branches_and_tags_as_text_and_json() {
    let r = Repo::new();
    let main = r.ok(&["rev-parse", "main"]).trim().to_owned();
    let created = r.json(&["branch", "run"]);
    assert_eq!(created["branch"], "run");
    assert_eq!(created["commit"], main.as_str());
    assert_eq!(r.json(&["branch"]), serde_json::json!(["main", "run"]));
    assert_eq!(r.ok(&["branch"]), "* main\n  run\n");
    assert!(
        r.ok(&["branch", "from-run", "run"])
            .starts_with(&format!("Created branch from-run at {}", &main[..12]))
    );
    assert_eq!(
        r.ok(&["branch", "-d", "from-run"]),
        "Deleted branch from-run\n"
    );
    r.cmd(&["branch", "-d", "from-run"]).failure().code(2);

    assert_eq!(r.ok(&["tag", "v1", "main"]).trim(), main);
    let t = r.json(&["tag", "v2", "run"]);
    assert_eq!(
        (t["tag"].as_str(), t["commit"].as_str()),
        (Some("v2"), Some(main.as_str()))
    );
    assert_eq!(r.ok(&["tag"]), "v1\nv2\n");
    assert_eq!(
        r.json(&["tag"]),
        serde_json::json!({"v1": main.clone(), "v2": main.clone()})
    );
    assert_eq!(r.ok(&["rev-parse", "v2"]).trim(), main);
    r.cmd(&["rev-parse", "nope"]).failure().code(2);
}

#[test]
fn protection_patterns_are_listed_added_once_and_removed() {
    let r = Repo::raw();
    assert_eq!(r.json(&["protect", "list"]), serde_json::json!(["main"]));
    r.ok(&["protect", "add", "release-*"]);
    // Adding a pattern twice keeps one.
    assert_eq!(
        r.json(&["protect", "add", "release-*"]),
        serde_json::json!(["main", "release-*"])
    );
    assert_eq!(r.ok(&["protect", "remove", "main"]), "release-*\n");
    assert_eq!(r.ok(&["protect"]), "release-*\n");
}

#[test]
fn a_deleted_branch_is_listed_restored_and_purged() {
    let r = Repo::new();
    let make = |content: &str| {
        r.put("run", "out.csv", content);
        r.ok(&["commit", "run", "-m", content]);
        r.ok(&["branch", "-d", "run"]);
    };
    r.ok(&["branch", "run"]);
    make("first");
    r.ok(&["branch", "run"]);
    make("second");
    let gc = r.ok(&["gc", "--grace", "0s", "--delete"]);
    assert!(gc.contains("deleted 0 data objects"), "{gc}");

    let list = r.ok(&["branch", "--deleted"]);
    assert_eq!(list.lines().count(), 2, "{list}");
    for line in list.lines() {
        assert!(line.contains("  delete      "), "{line}");
        assert!(line.ends_with("  run  kept 6d 23h more"), "{line}");
    }
    let json: serde_json::Value =
        serde_json::from_str(&r.ok(&["--json", "branch", "--deleted"])).unwrap();
    let id = json[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        (&json[0]["kind"], &json[0]["name"]),
        (&"delete".into(), &"run".into())
    );

    // The newest one comes back.
    let restored = r.ok(&["branch", "--restore", "run"]);
    assert!(
        restored.starts_with("Restored branch run at "),
        "{restored}"
    );
    assert_eq!(r.ok(&["cat", "run", "out.csv"]), "second");
    let none = r.cmd(&["branch", "--restore", "nope"]).failure();
    assert!(stderr(&none).contains("deleted branch nope"));

    assert_eq!(r.ok(&["branch", "--purge", &id]), format!("Purged {id}\n"));
    assert_eq!(r.ok(&["branch", "--deleted"]).lines().count(), 1);
    r.cmd(&["branch", "--purge", &id]).failure();
    r.cmd(&["branch", "--deleted", "run"]).failure();
}

#[test]
fn fsck_and_gc_as_text() {
    let r = Repo::new();
    r.put("main", "a.csv", "1\n");
    r.ok(&["commit", "main", "-m", "a"]);
    let out = r.ok(&["fsck", "--sample", "0.5"]);
    assert!(out.starts_with("Checked 1 refs, "), "{out}");
    assert!(out.ends_with("No problems found.\n"), "{out}");
    let bad = r.cmd(&["fsck", "--sample", "2"]).failure().code(1);
    assert!(stderr(&bad).contains("--sample must be between 0 and 1"));

    // Damage: a missing data object, reported per problem, exit code 7.
    let data = r.0.path().join("data");
    for shard in std::fs::read_dir(&data).unwrap() {
        for obj in std::fs::read_dir(shard.unwrap().path()).unwrap() {
            std::fs::remove_file(obj.unwrap().path()).unwrap();
        }
    }
    let damaged = r.cmd(&["fsck"]).code(7);
    let text = stdout(&damaged);
    assert!(text.contains("data-missing"), "{text}");
    assert!(!text.contains("No problems found."), "{text}");

    r.ok(&["branch", "tmp"]);
    r.put("tmp", "junk", "x");
    r.ok(&["commit", "tmp", "-m", "junk"]);
    r.ok(&["branch", "--recovery-window", "0"]); // gc may collect it at once
    r.ok(&["branch", "-d", "tmp"]);
    let dry = r.ok(&["gc", "--grace", "0s"]);
    assert!(dry.contains("would delete 1 data objects"), "{dry}");
    assert!(dry.contains("would be retired"), "{dry}");
    assert!(
        dry.ends_with("Dry run: pass --delete to delete.\n"),
        "{dry}"
    );
    let real = r.ok(&["gc", "--grace", "0s", "--delete"]);
    assert!(real.contains("deleted 1 data objects"), "{real}");
    assert!(!real.contains("Dry run"), "{real}");
}

#[test]
fn access_finds_its_server_and_checks_its_arguments() {
    let s = Server::start();
    let repo = format!("{}/r", s.url());

    // The server from --repo (its last segment dropped), or from --server.
    let granted = stdout(
        &ledge_as(
            &s.admin,
            &repo,
            &["access", "grant", "reader", "user:ann", "--scope", "r"],
        )
        .success(),
    );
    assert!(
        granted.starts_with("granted reader on r to user:ann ("),
        "{granted}"
    );
    let listed: serde_json::Value = serde_json::from_str(&stdout(
        &ledge_as(
            &s.admin,
            "./local",
            &[
                "--json",
                "access",
                "--server",
                &format!("{}/", s.url()),
                "list",
            ],
        )
        .success(),
    ))
    .unwrap();
    let id = listed[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(listed[0]["subject"]["name"], "ann");

    // A local --repo and no --server: nothing to talk to.
    let none = ledge_as(&s.admin, "./local", &["access", "list"])
        .failure()
        .code(1);
    assert!(
        stderr(&none).contains("needs a ledge-server"),
        "{}",
        stderr(&none)
    );
    let bare = ledge_as(&s.admin, "http://host", &["access", "list"])
        .failure()
        .code(1);
    assert!(
        stderr(&bare).contains("expected <server URL>/<repository>"),
        "{}",
        stderr(&bare)
    );
    for subject in ["robot:x", "user:"] {
        let bad = ledge_as(
            &s.admin,
            &repo,
            &["access", "grant", "writer", subject, "--scope", "x"],
        )
        .failure();
        assert!(
            stderr(&bad).contains("subject must be"),
            "{subject}: {}",
            stderr(&bad)
        );
    }

    // Role bindings are an admin's business.
    ledge_as(&s.user, &repo, &["access", "list"])
        .failure()
        .code(1);
    ledge_as(&s.user, &repo, &["access", "revoke", &id])
        .failure()
        .code(1);

    // Revoked, quietly with --json.
    assert_eq!(
        stdout(&ledge_as(&s.admin, &repo, &["--json", "access", "revoke", &id]).success()),
        ""
    );
    assert_eq!(
        stdout(&ledge_as(&s.admin, &repo, &["--json", "access", "list"]).success()).trim(),
        "[]"
    );
}
