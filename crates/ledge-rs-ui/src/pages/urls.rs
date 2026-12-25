//! URL builders for every page (`impl Ui`).

use super::{Ui, enc};
use std::fmt::Write as _;

impl Ui {
    pub(super) fn repo_url(&self, repo: &str, rest: &str) -> String {
        format!("{}/r/{}{rest}", self.base, enc(repo))
    }
    pub(super) fn tree_url(&self, repo: &str, r: &str, path: &str) -> String {
        self.repo_url(repo, &format!("/tree?ref={}&path={}", enc(r), enc(path)))
    }
    pub(super) fn blob_url(&self, repo: &str, r: &str, path: &str) -> String {
        self.repo_url(repo, &format!("/blob?ref={}&path={}", enc(r), enc(path)))
    }
    /// The file view, keeping the user's query (if any) on another version.
    pub(super) fn blob_q_url(&self, repo: &str, r: &str, path: &str, q: Option<&str>) -> String {
        match q {
            Some(q) => format!("{}&q={}", self.blob_url(repo, r, path), enc(q)),
            None => self.blob_url(repo, r, path),
        }
    }
    pub(super) fn history_url(&self, repo: &str, r: &str, path: &str, q: Option<&str>) -> String {
        let mut url = self.repo_url(repo, &format!("/history?ref={}&path={}", enc(r), enc(path)));
        if let Some(q) = q {
            let _ = write!(url, "&q={}", enc(q));
        }
        url
    }
    /// A branch's uncommitted changes (#48).
    pub(super) fn changes_url(&self, repo: &str, branch: &str) -> String {
        self.repo_url(repo, &format!("/changes?ref={}", enc(branch)))
    }
    pub(super) fn commit_url(&self, repo: &str, id: &str) -> String {
        self.repo_url(repo, &format!("/commit/{id}"))
    }
    pub(super) fn log_url(&self, repo: &str, r: &str) -> String {
        self.repo_url(repo, &format!("/log?ref={}", enc(r)))
    }
    pub(super) fn compare_url(&self, repo: &str, base: &str, head: &str) -> String {
        self.repo_url(
            repo,
            &format!("/compare?base={}&head={}", enc(base), enc(head)),
        )
    }
    pub(super) fn sql_url(&self, repo: &str, r: &str, q: &str) -> String {
        self.repo_url(repo, &format!("/sql?ref={}&q={}", enc(r), enc(q)))
    }
}
