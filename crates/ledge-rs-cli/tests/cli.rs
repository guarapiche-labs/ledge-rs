//! End-to-end: drive the `ledge` binary through a run-branch workflow on a local repo.

use assert_cmd::Command;

struct Repo(tempfile::TempDir);

impl Repo {
    fn new() -> Self {
        let r = Self(tempfile::tempdir().unwrap());
        r.ok(&["init"]);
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

    let json: serde_json::Value = serde_json::from_str(&r.ok(&["--json", "ls", "main"])).unwrap();
    assert_eq!(json[0]["path"], "out/a.csv");
    let json: serde_json::Value =
        serde_json::from_str(&r.ok(&["--json", "log", "-n", "1", "run-1"])).unwrap();
    assert_eq!(json[0]["commit"]["metadata"]["run"], "1");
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
