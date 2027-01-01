//! End-to-end: drive the `ledge` binary through a run-branch workflow on a local repo.

use assert_cmd::Command;

struct Repo(tempfile::TempDir);

impl Repo {
    /// A fresh repository with default settings (main protected).
    fn raw() -> Self {
        let r = Self(tempfile::tempdir().unwrap());
        r.ok(&["init"]);
        r
    }

    /// For workflows that write to main directly; protection has its own test.
    fn new() -> Self {
        let r = Self::raw();
        r.ok(&["protect", "remove", "main"]);
        r
    }
    fn cmd(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        Command::cargo_bin("ledge")
            .unwrap()
            .env("LEDGE_REPO", self.0.path())
            .env("LEDGE_COMMITTER", "tester")
            .args(args)
            .assert()
    }
    fn ok(&self, args: &[&str]) -> String {
        String::from_utf8(self.cmd(args).success().get_output().stdout.clone()).unwrap()
    }
    fn put(&self, branch: &str, path: &str, content: &str) {
        Command::cargo_bin("ledge")
            .unwrap()
            .env("LEDGE_REPO", self.0.path())
            .args(["put", branch, "-", path])
            .write_stdin(content)
            .assert()
            .success();
    }
}

#[test]
fn run_branch_workflow() {
    let r = Repo::new();
    assert_eq!(r.ok(&["branch"]).trim(), "* main");
    r.ok(&["branch", "run-1"]);
    r.put("run-1", "out/a.csv", "a,b\n1,2\n");
    assert_eq!(r.ok(&["status", "run-1"]), "A\tout/a.csv\n");
    r.ok(&["commit", "run-1", "-m", "outputs", "--meta", "run=1"]);
    assert_eq!(r.ok(&["status", "run-1"]), "");
    assert_eq!(r.ok(&["diff", "main", "run-1"]), "A\tout/a.csv\n");
    r.cmd(&["cat", "main", "out/a.csv"]).failure().code(2);

    r.ok(&["merge", "run-1", "main"]);
    assert_eq!(r.ok(&["cat", "main", "out/a.csv"]), "a,b\n1,2\n");
    assert!(
        r.ok(&["log", "--oneline"])
            .starts_with(&r.ok(&["rev-parse", "main"])[..12])
    );
    assert!(
        r.ok(&["log", "main", "-n", "1"])
            .contains("Merge run-1 into main")
    );
    r.ok(&["tag", "v1", "main"]);
    assert_eq!(r.ok(&["tag"]).trim(), "v1");
    assert_eq!(r.ok(&["rev-parse", "v1"]), r.ok(&["rev-parse", "main"]));

    let json: serde_json::Value =
        serde_json::from_str(&r.ok(&["--json", "ls", "-R", "main"])).unwrap();
    assert_eq!(json[0]["path"], "out/a.csv");
    let json: serde_json::Value = serde_json::from_str(&r.ok(&["--json", "ls", "main"])).unwrap();
    assert_eq!(json[0]["path"], "out/");
    assert_eq!(json[0]["type"], "dir");
    let json: serde_json::Value =
        serde_json::from_str(&r.ok(&["--json", "log", "-n", "1", "run-1"])).unwrap();
    assert_eq!(json[0]["commit"]["metadata"]["run"], "1");
}

/// Path history (design 0008): `ledge log <ref> -- <path>`.
#[test]
fn log_of_a_path() {
    let r = Repo::new();
    r.put("main", "a.csv", "1");
    r.ok(&["commit", "main", "-m", "add a"]);
    r.put("main", "b.csv", "1");
    r.ok(&["commit", "main", "-m", "add b"]);
    r.put("main", "a.csv", "2");
    r.ok(&["commit", "main", "-m", "change a"]);
    let messages = |args: &[&str]| -> Vec<String> {
        r.ok(args)
            .lines()
            .map(|l| l.split_once(' ').unwrap().1.to_owned())
            .collect()
    };
    assert_eq!(
        messages(&["log", "--oneline", "main", "--", "a.csv"]),
        ["change a", "add a"]
    );
    assert_eq!(messages(&["log", "--oneline", "--", "b.csv"]), ["add b"]);
    assert_eq!(
        messages(&["log", "--oneline", "-n", "1", "main", "--", "a.csv"]),
        ["change a"]
    );
    let json: serde_json::Value =
        serde_json::from_str(&r.ok(&["--json", "log", "main", "--", "b.csv"])).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 1);
    assert_eq!(json[0]["commit"]["message"], "add b");
}

/// Row-level diffs (design 0009): `ledge diff --rows`.
#[cfg(feature = "tables")]
#[test]
fn diff_rows() {
    let r = Repo::new();
    r.put("main", "people.csv", "id,name\n1,Ada\n2,Grace\n");
    r.put("main", "notes.txt", "a");
    r.ok(&["commit", "main", "-m", "v1"]);
    r.put("main", "people.csv", "id,name\n1,Ada\n3,Edsger\n");
    r.put("main", "notes.txt", "b");
    r.ok(&["commit", "main", "-m", "v2"]);
    assert_eq!(
        r.ok(&["diff", "main~1", "main", "--rows"]),
        "M\tnotes.txt\nM\tpeople.csv\t-1 +1 rows\n\t±\tid\tname\n\t-\t2\tGrace\n\t+\t3\tEdsger\n"
    );
    // a path filter, also without --rows
    assert_eq!(
        r.ok(&["diff", "main~1", "main", "people.csv"]),
        "M\tpeople.csv\n"
    );
    let json: serde_json::Value =
        serde_json::from_str(&r.ok(&["--json", "diff", "main~1", "main", "--rows", "people.csv"]))
            .unwrap();
    assert_eq!(
        json,
        serde_json::json!([{
            "path": "people.csv",
            "change": "changed",
            "columns": ["id", "name"],
            "removed": [{"id": 2, "name": "Grace"}],
            "added": [{"id": 3, "name": "Edsger"}],
        }])
    );
}

/// Filesystem operations (design 0006): cp, mv, rm -r, one-level ls.
/// #150: a lean build (`--no-default-features`) keeps every command, and
/// the ones it left out say which feature brings them back.
/// #250: `--help` names every kind of `--repo`, the server URL included, and
/// `ledge ui` explains that it needs storage, not a server.
#[test]
fn help_names_every_repo_kind() {
    let out = Command::cargo_bin("ledge")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let help = String::from_utf8(out).unwrap();
    for kind in [
        "file:///path",
        "s3://bucket/prefix",
        "az://container/prefix",
        "https://server/<repo>",
    ] {
        assert!(help.contains(kind), "{kind} missing from:\n{help}");
    }
    // every command has a description (`gc`'s had moved onto `fsck`)
    let commands = help
        .split("Commands:\n")
        .nth(1)
        .and_then(|s| s.split("\n\n").next())
        .unwrap();
    for line in commands.lines() {
        let mut parts = line.split_whitespace();
        let name = parts.next().unwrap();
        assert!(parts.next().is_some(), "`{name}` has no description");
    }
    #[cfg(feature = "ui")]
    {
        let out = Command::cargo_bin("ledge")
            .unwrap()
            .args(["--repo", "https://ledge.example.com/lake", "ui"])
            .assert()
            .failure()
            .get_output()
            .stderr
            .clone();
        let err = String::from_utf8(out).unwrap();
        assert!(err.contains("serves the UI itself at /ui"), "{err}");
    }
}

#[cfg(not(any(feature = "ui", feature = "tables")))]
#[test]
fn lean_build_explains_missing_features() {
    let r = Repo::new();
    r.put("main", "people.csv", "id\n1\n");
    r.ok(&["commit", "main", "-m", "load"]);
    assert!(r.ok(&["diff", "main~1", "main"]).contains("people.csv"));
    for (args, feature) in [
        (&["diff", "main~1", "main", "--rows"][..], "`tables`"),
        (&["ui", "--listen", "127.0.0.1:0"][..], "`ui`"),
    ] {
        let out = r.cmd(args).failure().get_output().stderr.clone();
        let err = String::from_utf8(out).unwrap();
        assert!(
            err.contains("not in this build") && err.contains(feature),
            "{err}"
        );
    }
}

/// #249: output into a closed pipe (`ledge log | head -1`) ends quietly with
/// status 0, as `git` does, instead of a panic. The pipe's read end is closed
/// before `ledge` starts, so its first write always fails.
#[test]
fn closed_stdout_is_not_a_crash() {
    let r = Repo::new();
    r.put("main", "a.txt", &"x".repeat(256 * 1024));
    r.ok(&["commit", "main", "-m", "one"]);
    for args in [&["log"][..], &["ls", "main"], &["cat", "main", "a.txt"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = std::process::Command::new(assert_cmd::cargo::cargo_bin("ledge"))
            .env("LEDGE_REPO", r.0.path())
            .args(args)
            .stdout(writer)
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {:?} {err}", out.status);
        assert!(err.is_empty(), "{args:?}: {err}");
    }
}

#[test]
fn copy_move_and_recursive_delete() {
    let r = Repo::new();
    r.put("main", "raw/2026/a.csv", "a");
    r.put("main", "raw/2026/b.csv", "b");
    r.put("main", "raw/readme", "r");
    r.ok(&["commit", "main", "-m", "raw"]);
    assert_eq!(
        r.ok(&["ls", "main", "raw"]),
        format!("{:>12}  raw/2026/\n{:>12}  raw/readme\n", "dir", 1)
    );
    assert_eq!(
        r.ok(&["cp", "-r", "main", "raw/2026", "archive/2026"]),
        "Copied 2 paths (uncommitted)\n"
    );
    r.ok(&["mv", "main", "raw/readme", "README"]);
    assert_eq!(
        r.ok(&["--json", "rm", "-r", "main", "raw"]),
        "{\"count\":2}\n"
    );
    r.ok(&["commit", "main", "-m", "reorganise"]);
    assert_eq!(r.ok(&["cat", "main", "archive/2026/b.csv"]), "b");
    assert_eq!(r.ok(&["cat", "main", "README"]), "r");
    let all = r.ok(&["ls", "-R", "main"]);
    assert!(!all.contains("raw/"), "{all}");
    // restore an old version from history
    r.ok(&[
        "cp",
        "--from-ref",
        "main~1",
        "main",
        "raw/readme",
        "restored",
    ]);
    assert_eq!(r.ok(&["cat", "main", "restored"]), "r");
    // errors are reported, not ignored
    r.cmd(&["cp", "main", "archive", "x"]).failure();
}

/// `ledge fsck` (design 0007): clean, then exit code 7 after damage.
#[test]
fn fsck_reports_damage() {
    let r = Repo::new();
    r.put("main", "a.csv", "x,y\n1,2\n");
    r.ok(&["commit", "main", "-m", "a"]);
    assert!(
        r.ok(&["fsck", "--verify-data"])
            .contains("No problems found.")
    );
    // overwrite the data object behind ledge's back, keeping its size
    let data = r.0.path().join("data");
    let shard = std::fs::read_dir(&data)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let obj = std::fs::read_dir(shard)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(&obj, "x,y\n9,9\n").unwrap();
    r.ok(&["fsck"]); // presence and size are fine
    let out = r.cmd(&["--json", "fsck", "--sample", "1"]).code(7);
    let v: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["problems"][0]["kind"], "data-checksum");
}

/// Signed commits (ADR 0009) with an embedded repository: signed while
/// the key is configured; an unsigned commit afterwards fails `ledge verify`.
#[test]
fn signed_commits_and_verify() {
    // a throwaway key, written as PKCS#8 PEM (the format openssl writes)
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("signing.pem");
    let pem = ledge_rs_core::signing::SigningKey::from_seed(&[42; 32]).to_pem();
    std::fs::write(&key, pem.as_bytes()).unwrap();
    let r = Repo::new();
    let signed = |args: &[&str]| {
        Command::cargo_bin("ledge")
            .unwrap()
            .env("LEDGE_REPO", r.0.path())
            .env("LEDGE_SIGNING_KEY_FILE", &key)
            .args(args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone()
    };
    r.put("main", "a.csv", "a\n");
    signed(&["commit", "main", "-m", "signed"]);
    let log = String::from_utf8(signed(&["log", "main", "-n", "1"])).unwrap();
    assert!(log.contains("Signed: ed25519 key "), "{log}");
    let out = String::from_utf8(signed(&["verify"])).unwrap();
    assert!(out.contains("1 signed, 1 verified"), "{out}");

    r.put("main", "b.csv", "b\n");
    r.ok(&["commit", "main", "-m", "no key"]);
    let out = r.cmd(&["--json", "verify", "main"]).code(7);
    let v: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["problems"][0]["kind"], "commit-unsigned");
}

#[test]
fn conflicts_dirty_branches_and_reset() {
    let r = Repo::new();
    r.put("main", "x", "base");
    r.ok(&["commit", "main", "-m", "seed"]);
    r.ok(&["branch", "a"]);
    r.ok(&["branch", "b"]);
    r.put("a", "x", "from-a");
    r.ok(&["commit", "a", "-m", "a"]);
    r.put("b", "x", "from-b");
    r.ok(&["commit", "b", "-m", "b"]);
    r.ok(&["merge", "a", "main"]);
    let out = r
        .cmd(&["merge", "b", "main"])
        .failure()
        .code(3)
        .get_output()
        .stderr
        .clone();
    assert!(String::from_utf8(out).unwrap().contains("conflict: x"));
    r.ok(&["merge", "b", "main", "--strategy", "source-wins"]);
    assert_eq!(r.ok(&["cat", "main", "x"]), "from-b");

    r.put("main", "dirty", "1");
    r.cmd(&["merge", "a", "main"]).failure().code(4);
    r.ok(&["reset", "main"]);
    assert_eq!(r.ok(&["status", "main"]), "");
    r.ok(&["reset", "main", "--hard", "main~1"]);
    assert_eq!(r.ok(&["cat", "main", "x"]), "from-a");
    r.cmd(&["revert", "main", "main"]).failure().code(1); // merge commit: needs -m
    r.ok(&["revert", "main", "main", "-m", "1"]);
    assert_eq!(r.ok(&["cat", "main", "x"]), "base");
    r.cmd(&["commit", "main", "-m", "nothing"])
        .failure()
        .code(5);
}

#[test]
fn gc_is_a_dry_run_unless_asked() {
    let r = Repo::new();
    r.ok(&["branch", "tmp"]);
    r.put("tmp", "junk", "x");
    r.ok(&["commit", "tmp", "-m", "junk"]);
    r.ok(&["branch", "-d", "tmp"]);
    let dry: serde_json::Value =
        serde_json::from_str(&r.ok(&["--json", "gc", "--grace", "0s"])).unwrap();
    assert_eq!(
        (dry["dry_run"].as_bool(), dry["data_deleted"].as_u64()),
        (Some(true), Some(1))
    );
    let real: serde_json::Value =
        serde_json::from_str(&r.ok(&["--json", "gc", "--grace", "0s", "--delete"])).unwrap();
    assert_eq!(real["data_deleted"], 1);
    let again: serde_json::Value =
        serde_json::from_str(&r.ok(&["--json", "gc", "--grace", "0s"])).unwrap();
    assert_eq!(again["data_deleted"], 0);
    r.cmd(&["gc", "--grace", "3w"]).failure();
}

#[test]
fn main_is_protected_by_default_and_merges_still_land() {
    let r = Repo::raw();
    assert_eq!(r.ok(&["protect"]).trim(), "main");
    Command::cargo_bin("ledge")
        .unwrap()
        .env("LEDGE_REPO", r.0.path())
        .args(["put", "main", "-", "x"])
        .write_stdin("direct")
        .assert()
        .failure()
        .code(6);
    r.ok(&["branch", "run"]);
    r.put("run", "x", "via merge");
    r.ok(&[
        "commit",
        "run",
        "-m",
        "out",
        "--author",
        "alice@example.com",
    ]);
    r.ok(&["merge", "run", "main"]);
    assert_eq!(r.ok(&["cat", "main", "x"]), "via merge");
    let log = r.ok(&["log", "run", "-n", "1"]);
    assert!(
        log.contains("Author: alice@example.com") && log.contains("Commit: tester"),
        "{log}"
    );
    r.ok(&["protect", "add", "release-*"]);
    r.ok(&["branch", "release-1"]);
    r.cmd(&["branch", "-d", "release-1"]).failure().code(6);
}

/// The same binary against ledge-server over HTTP, authenticated with an access key.
#[test]
fn remote_repository_over_http() {
    use std::collections::HashSet;
    use std::sync::Arc;

    use ledge_rs_server::identity::{AuthMode, Authenticator};
    use ledge_rs_server::principals::PrincipalStore;
    use ledge_rs_server::{AppState, Catalog, router};

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let store: Arc<dyn object_store::ObjectStore> =
                Arc::new(object_store::memory::InMemory::new());
            let principals = PrincipalStore::new(store.clone(), "");
            principals
                .bootstrap_admin("ci-admin", "LKCLITESTADMIN000001", "cli-test-admin-secret")
                .await
                .unwrap();
            let auth = Authenticator::new(principals, None, HashSet::new());
            let state = Arc::new(AppState {
                catalog: Catalog::new(store, ""),
                auth: AuthMode::Enforced(Arc::new(auth)),
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            axum::serve(listener, router(state)).await.unwrap();
        });
    });
    let addr = rx.recv().unwrap();
    let repo = format!("http://{addr}/remote-cli");
    let ledge = |args: &[&str]| {
        Command::cargo_bin("ledge")
            .unwrap()
            .env("LEDGE_REPO", &repo)
            .env("LEDGE_ACCESS_KEY_ID", "LKCLITESTADMIN000001")
            .env("LEDGE_SECRET_ACCESS_KEY", "cli-test-admin-secret")
            .args(args)
            .assert()
    };
    let out = |a: assert_cmd::assert::Assert| {
        String::from_utf8(a.success().get_output().stdout.clone()).unwrap()
    };

    out(ledge(&["init"]));
    out(ledge(&["branch", "run"]));
    Command::cargo_bin("ledge")
        .unwrap()
        .env("LEDGE_REPO", &repo)
        .env("LEDGE_ACCESS_KEY_ID", "LKCLITESTADMIN000001")
        .env("LEDGE_SECRET_ACCESS_KEY", "cli-test-admin-secret")
        .args(["put", "run", "-", "out/x.csv"])
        .write_stdin("remote!")
        .assert()
        .success();
    assert_eq!(out(ledge(&["status", "run"])), "A\tout/x.csv\n");
    out(ledge(&[
        "commit",
        "run",
        "-m",
        "remote commit",
        "--author",
        "alice@example.com",
    ]));
    out(ledge(&["merge", "run", "main"]));
    assert_eq!(out(ledge(&["cat", "main", "out/x.csv"])), "remote!");
    let log = out(ledge(&["log", "run", "-n", "1"]));
    assert!(
        log.contains("Author: alice@example.com") && log.contains("Commit: ci-admin"),
        "{log}"
    );
    ledge(&["put", "main", "-", "x"]).failure().code(6); // protected, over HTTP too
    Command::cargo_bin("ledge")
        .unwrap()
        .env("LEDGE_REPO", &repo)
        .args(["branch"])
        .assert()
        .failure(); // no credentials

    // role bindings (ADR 0008)
    let granted = out(ledge(&[
        "--json",
        "access",
        "grant",
        "writer",
        "service:ci",
        "--scope",
        "remote-*",
    ]));
    let id = serde_json::from_str::<serde_json::Value>(&granted).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let listed = out(ledge(&["access", "list"]));
    assert!(
        listed.contains(&format!("{id}\twriter\tservice:ci\tremote-*")),
        "{listed}"
    );
    let bad = ledge(&["access", "grant", "writer", "robot", "--scope", "x"]).failure();
    let err = String::from_utf8_lossy(&bad.get_output().stderr).into_owned();
    assert!(err.contains("subject must be"), "{err}");
    out(ledge(&["access", "revoke", &id]));
    assert_eq!(out(ledge(&["access", "list"])), "");
}

#[test]
#[allow(clippy::too_many_lines)] // one end-to-end story
fn cli_audit_log_and_verify() {
    use std::sync::Arc;
    use std::time::Duration;

    use ledge_rs_core::{AuditKey, LocalStore, Store};
    use ledge_rs_server::audit::{Audit, AuditConfig, StorageConfig};
    use ledge_rs_server::identity::AuthMode;
    use ledge_rs_server::{AppState, Catalog, router_with_audit};

    let dir = tempfile::tempdir().unwrap();
    let dir_path = dir.path().to_path_buf();
    let secret = "0123456789abcdef0123456789abcdef";

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let store: Arc<dyn object_store::ObjectStore> =
                Arc::new(LocalStore::new(&dir_path).unwrap());
            let audit = Audit::start(AuditConfig {
                log: false,
                reads: true,
                trusted_proxies: Vec::new(),
                storage: Some(StorageConfig {
                    store: Store::new(store.clone(), ""),
                    key: AuditKey::new(secret, None).unwrap(),
                    flush_interval: Duration::from_secs(60),
                    sync: true,
                    replica: Some("cli-pod".into()),
                }),
            })
            .await;
            let state = Arc::new(AppState {
                catalog: Catalog::new(store, "").with_observer(audit.clone(), 100),
                auth: AuthMode::None,
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            axum::serve(listener, router_with_audit(state, audit))
                .await
                .unwrap();
        });
    });

    let addr = rx.recv().unwrap();
    let server = format!("http://{addr}");
    let remote_repo = format!("{server}/audited");

    Command::cargo_bin("ledge")
        .unwrap()
        .env("LEDGE_REPO", &remote_repo)
        .arg("init")
        .assert()
        .success();

    // 1. Read audit log over HTTP (`ledge audit log --server ...`).
    let log_out = Command::cargo_bin("ledge")
        .unwrap()
        .args([
            "--json",
            "audit",
            "--server",
            &server,
            "log",
            "--repository",
            "audited",
            "--since",
            "24h",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value = serde_json::from_slice(&log_out).unwrap();
    assert_eq!(parsed["storage_enabled"], true);
    assert!(parsed["events"].as_array().unwrap().len() >= 2);

    // 2. Verify directly against storage (`ledge audit verify` -> exit 0).
    Command::cargo_bin("ledge")
        .unwrap()
        .env("LEDGE_INTEGRITY_KEY", secret)
        .args(["--repo", dir.path().to_str().unwrap(), "audit", "verify"])
        .assert()
        .success();

    // 3. Wrong integrity key or tampered manifest exits with code 7!
    Command::cargo_bin("ledge")
        .unwrap()
        .env("LEDGE_INTEGRITY_KEY", "wrong-secret-0123456789abcdef012345")
        .args(["--repo", dir.path().to_str().unwrap(), "audit", "verify"])
        .assert()
        .failure()
        .code(7);

    // 4. The same, read from storage directly, as text and JSON (#348).
    let ledge_dir = |args: &[&str]| {
        let mut c = Command::cargo_bin("ledge").unwrap();
        c.env("LEDGE_INTEGRITY_KEY", secret)
            .arg("--repo")
            .arg(dir.path())
            .args(args);
        c.assert()
    };
    let text = ledge_dir(&["audit", "log", "--repository", "audited"]).success();
    let text = String::from_utf8(text.get_output().stdout.clone()).unwrap();
    assert!(
        text.lines()
            .any(|l| l.contains("\tadmin") && l.contains("repo.create audited")),
        "{text}"
    );
    let text = ledge_dir(&["audit", "log", "--kind", "request", "--since", "1h"]).success();
    let text = String::from_utf8(text.get_output().stdout.clone()).unwrap();
    assert!(
        text.lines().all(|l| l.contains("\trequest")) && text.contains("-> 200"),
        "{text}"
    );
    let out = ledge_dir(&["--json", "audit", "verify"]).success();
    let report: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert!(report["events"].as_u64().unwrap() >= 2, "{report}");
    let text = ledge_dir(&["audit", "verify"]).success();
    let text = String::from_utf8(text.get_output().stdout.clone()).unwrap();
    assert!(
        text.starts_with("Verified 1 replica stream(s)") && text.contains("No problems found."),
        "{text}"
    );

    // 5. The text form of the server's log.
    let out = Command::cargo_bin("ledge")
        .unwrap()
        .args([
            "audit",
            "--server",
            &server,
            "log",
            "--repository",
            "audited",
        ])
        .assert()
        .success();
    let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(text.contains("repo.create audited"), "{text}");

    // 6. An unregistered stream is printed as a notice and still exits 0 (#191).
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir_path = dir.path().to_path_buf();
    let secret_owned = secret.to_owned();
    rt.block_on(async move {
        use ledge_rs_core::{AuditKey, AuditWriter, LocalStore, Store};
        let raw: std::sync::Arc<dyn object_store::ObjectStore> =
            std::sync::Arc::new(LocalStore::new(&dir_path).unwrap());
        let root = Store::new(raw, "");
        let k = AuditKey::new(&secret_owned, None).unwrap();
        let (orig_manifest, _) = root
            .get("_ledge/audit/streams.json")
            .await
            .unwrap()
            .unwrap();
        let w = AuditWriter::new(root.clone(), k, Some("unreg-pod".into()));
        w.push_line(r#"{"v":1,"kind":"request","time":1,"repo":"audited","status":200}"#.into());
        w.flush().await.unwrap();
        // Restore the pre-registration manifest, keeping batch + head file.
        root.put("_ledge/audit/streams.json", orig_manifest)
            .await
            .unwrap();
    });
    let out = ledge_dir(&["audit", "verify"]).success();
    let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(
        text.contains("notice: stream-unregistered") && text.contains("No problems found."),
        "{text}"
    );
    let out = ledge_dir(&["--json", "audit", "verify"]).success();
    let report: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(report["problems"], serde_json::json!([]));
    assert_eq!(report["notices"][0]["kind"], "stream-unregistered");

    // 7. Refused: no key, and a server instead of storage.
    let err = Command::cargo_bin("ledge")
        .unwrap()
        .env_remove("LEDGE_INTEGRITY_KEY")
        .arg("--repo")
        .arg(dir.path())
        .args(["audit", "verify"])
        .assert()
        .failure();
    let msg = String::from_utf8(err.get_output().stderr.clone()).unwrap();
    assert!(msg.contains("needs --integrity-key"), "{msg}");
    let err = Command::cargo_bin("ledge")
        .unwrap()
        .env("LEDGE_INTEGRITY_KEY", secret)
        .args(["--repo", &remote_repo, "audit", "verify"])
        .assert()
        .failure();
    let msg = String::from_utf8(err.get_output().stderr.clone()).unwrap();
    assert!(msg.contains("checks object storage directly"), "{msg}");
}

/// `ledge ui` serves a local repository, and an empty directory as an empty
/// catalog; a server URL is refused (#348).
#[cfg(feature = "ui")]
#[test]
fn ledge_ui_serves_storage_and_refuses_servers() {
    use std::io::{Read, Write};
    use std::process::{Command as Std, Stdio};

    let get = |port: u16, path: &str| -> Option<String> {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        )
        .ok()?;
        let mut out = String::new();
        s.read_to_string(&mut out).ok()?;
        Some(out)
    };
    let serve = |repo: &std::path::Path| {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = Std::new(assert_cmd::cargo::cargo_bin("ledge"))
            .arg("--repo")
            .arg(repo)
            .args(["ui", "--listen", &format!("127.0.0.1:{port}")])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        for _ in 0..100 {
            if let Some(page) = get(port, "/ui/") {
                return (child, port, page);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let mut child = child;
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        panic!(
            "ledge ui didn't start: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let r = Repo::new();
    r.ok(&["branch", "dev"]);
    let (mut child, port, page) = serve(r.0.path());
    let home = get(port, "/").unwrap();
    assert!(
        home.starts_with("HTTP/1.1 303") || home.contains("location: /ui"),
        "{home}"
    );
    assert!(
        page.contains("HTTP/1.1 200") || page.contains("308"),
        "{page}"
    );
    let name = r.0.path().file_name().unwrap().to_str().unwrap().to_owned();
    let overview = get(port, &format!("/ui/r/{name}")).unwrap();
    assert!(
        overview.contains("HTTP/1.1 200") && overview.contains("dev"),
        "{overview}"
    );
    assert!(get(port, "/ui/r/other").unwrap().contains("HTTP/1.1 404"));
    child.kill().unwrap();
    child.wait().unwrap();

    let empty = tempfile::tempdir().unwrap();
    let (mut child, port, _) = serve(empty.path());
    assert!(get(port, "/ui").unwrap().contains("No repositories yet"));
    child.kill().unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("serving an empty catalog"), "{stderr}");

    let err = Command::cargo_bin("ledge")
        .unwrap()
        .args(["--repo", "https://ledge.example.com/sales", "ui"])
        .assert()
        .failure();
    let msg = String::from_utf8(err.get_output().stderr.clone()).unwrap();
    assert!(msg.contains("serves the UI itself at /ui"), "{msg}");
}
