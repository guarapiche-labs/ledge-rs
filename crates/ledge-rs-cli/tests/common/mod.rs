//! Helpers shared by the CLI's test binaries: a local repository driven by
//! the `ledge` binary, and a ledge-server on a random port.
#![allow(dead_code)] // each test binary uses part of it

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;

use assert_cmd::Command;
use assert_cmd::assert::Assert;

/// A local repository in a temporary directory.
pub(crate) struct Repo(pub(crate) tempfile::TempDir);

impl Repo {
    /// A fresh repository with default settings (main protected).
    pub(crate) fn raw() -> Self {
        let r = Self(tempfile::tempdir().unwrap());
        r.ok(&["init"]);
        r
    }

    /// A fresh repository whose main accepts direct writes.
    pub(crate) fn new() -> Self {
        let r = Self::raw();
        r.ok(&["protect", "remove", "main"]);
        r
    }

    pub(crate) fn cmd(&self, args: &[&str]) -> Assert {
        Command::cargo_bin("ledge")
            .unwrap()
            .env("LEDGE_REPO", self.0.path())
            .env("LEDGE_COMMITTER", "tester")
            .args(args)
            .assert()
    }

    /// Run `args`, expect success, return stdout.
    pub(crate) fn ok(&self, args: &[&str]) -> String {
        stdout(&self.cmd(args).success())
    }

    /// `--json` output of `args`, parsed.
    pub(crate) fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        serde_json::from_str(&self.ok(&all)).unwrap()
    }

    /// Write `content` to `path` on `branch` (staged).
    pub(crate) fn put(&self, branch: &str, path: &str, content: &str) {
        Command::cargo_bin("ledge")
            .unwrap()
            .env("LEDGE_REPO", self.0.path())
            .args(["put", branch, "-", path])
            .write_stdin(content)
            .assert()
            .success();
    }
}

pub(crate) fn stdout(a: &Assert) -> String {
    String::from_utf8(a.get_output().stdout.clone()).unwrap()
}

pub(crate) fn stderr(a: &Assert) -> String {
    String::from_utf8_lossy(&a.get_output().stderr).into_owned()
}

/// An access key: id and secret.
#[derive(Clone, Debug)]
pub(crate) struct Key {
    pub(crate) id: String,
    pub(crate) secret: String,
}

/// A ledge-server on a random port, with an admin and a non-admin service
/// principal.
pub(crate) struct Server {
    pub(crate) addr: SocketAddr,
    pub(crate) admin: Key,
    pub(crate) user: Key,
}

impl Server {
    pub(crate) fn start() -> Self {
        use ledge_rs_server::identity::{AuthMode, Authenticator};
        use ledge_rs_server::principals::PrincipalStore;
        use ledge_rs_server::{AppState, Catalog, router};

        let admin = Key {
            id: "LKCLITESTADMIN000001".into(),
            secret: "cli-test-admin-secret".into(),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let boot = admin.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let store: Arc<dyn object_store::ObjectStore> =
                    Arc::new(object_store::memory::InMemory::new());
                let principals = PrincipalStore::new(store.clone(), "");
                principals
                    .bootstrap_admin("ci-admin", &boot.id, &boot.secret)
                    .await
                    .unwrap();
                principals.create("pipeline", false).await.unwrap();
                let k = principals.create_key("pipeline").await.unwrap();
                let user = Key {
                    id: k.access_key_id,
                    secret: k.secret,
                };
                let auth = Authenticator::new(principals, None, HashSet::new());
                let state = Arc::new(AppState {
                    catalog: Catalog::new(store, ""),
                    auth: AuthMode::Enforced(Arc::new(auth)),
                });
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send((listener.local_addr().unwrap(), user)).unwrap();
                axum::serve(listener, router(state)).await.unwrap();
            });
        });
        let (addr, user) = rx.recv().unwrap();
        Self { addr, admin, user }
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

/// `ledge` with `key`'s credentials and `args`; `LEDGE_REPO` is `repo`.
pub(crate) fn ledge_as(key: &Key, repo: &str, args: &[&str]) -> Assert {
    Command::cargo_bin("ledge")
        .unwrap()
        .env("LEDGE_REPO", repo)
        .env_remove("LEDGE_SERVER")
        .env("LEDGE_ACCESS_KEY_ID", &key.id)
        .env("LEDGE_SECRET_ACCESS_KEY", &key.secret)
        .args(args)
        .assert()
}
