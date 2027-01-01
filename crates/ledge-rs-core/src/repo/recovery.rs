//! The recovery window (design 0024): deleting a branch or a tag, and
//! `reset --hard`, leave a **tombstone** naming the commit left behind.
//! Until it expires, GC treats that commit as if a branch still pointed at
//! it, so `create_branch` can bring it back whatever the age of its data.
//!
//! Two orders make this safe, and only together:
//! - a writer's tombstone is stored **before** it touches the ref;
//! - GC lists the tombstones **after** it has read every ref
//!   (`gc_snapshot`), never at the same time.

use std::collections::HashSet;

use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};

use super::{Repository, now_ms, to_json};
use crate::error::{Error, Result};
use crate::id::CommitId;

/// Where tombstones live: operational state (ADR 0010), one object each.
pub(super) const RETAINED_PREFIX: &str = "_ledge/gc/retained";

/// The recovery window of a repository that doesn't set one.
pub const DEFAULT_RECOVERY_WINDOW_DAYS: u32 = 7;

/// The longest recovery window accepted: ten years.
const MAX_RECOVERY_WINDOW_DAYS: u32 = 3650;

pub(super) fn check_window(days: u32) -> Result<()> {
    if days <= MAX_RECOVERY_WINDOW_DAYS {
        return Ok(());
    }
    Err(Error::invalid(
        "recovery window (at most 3650 days)",
        days.to_string(),
    ))
}

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// What left a commit behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TombstoneKind {
    /// A branch was deleted.
    Delete,
    /// `reset --hard` moved a branch away.
    ResetHard,
    /// A tag was deleted.
    DeleteTag,
}

impl TombstoneKind {
    /// Its name in storage and in the API: `delete`, `reset-hard` or
    /// `delete-tag`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::ResetHard => "reset-hard",
            Self::DeleteTag => "delete-tag",
        }
    }
}

/// A commit that a deleted branch, a deleted tag or a `reset --hard` left
/// behind, and until when it is kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    /// Names it, for [`Repository::purge_deleted`].
    pub id: String,
    /// What left the commit behind.
    pub kind: TombstoneKind,
    /// The branch, or the tag.
    pub name: String,
    /// The commit: `create_branch(name, commit)` brings it back.
    pub commit: CommitId,
    /// When it happened, Unix milliseconds.
    pub time_ms: i64,
    /// Kept at least until then, Unix milliseconds.
    pub expires_ms: i64,
    /// Who did it.
    pub committer: String,
    /// On whose behalf, if different.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

/// A tombstone as stored; its id is in its key.
#[derive(Serialize, Deserialize)]
struct Stored {
    v: u32,
    kind: TombstoneKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    commit: CommitId,
    time_ms: i64,
    expires_ms: i64,
    committer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    author: Option<String>,
}

fn tombstone_key(id: &str) -> String {
    format!("{RETAINED_PREFIX}/{id}.json")
}

fn decode(key: &str, bytes: &[u8]) -> std::result::Result<Tombstone, String> {
    let id = key
        .rsplit('/')
        .next()
        .and_then(|n| n.strip_suffix(".json"))
        .ok_or("unexpected object name")?;
    let s: Stored = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if s.v != 1 {
        return Err(format!("unsupported version {}", s.v));
    }
    let name = match s.kind {
        TombstoneKind::DeleteTag => s.tag,
        TombstoneKind::Delete | TombstoneKind::ResetHard => s.branch,
    };
    Ok(Tombstone {
        id: id.to_owned(),
        kind: s.kind,
        name: name.ok_or("no branch or tag name")?,
        commit: s.commit,
        time_ms: s.time_ms,
        expires_ms: s.expires_ms,
        committer: s.committer,
        author: s.author,
    })
}

impl Repository {
    /// Keep `commit` recoverable for the repository's window. The tombstone
    /// is stored when this returns; only then may the ref be touched.
    pub(super) async fn retain(
        &self,
        kind: TombstoneKind,
        name: &str,
        commit: CommitId,
    ) -> Result<()> {
        let days = self.recovery_window().await?;
        if days == 0 {
            return Ok(());
        }
        let time_ms = now_ms();
        let is_tag = kind == TombstoneKind::DeleteTag;
        let stored = Stored {
            v: 1,
            kind,
            branch: (!is_tag).then(|| name.to_owned()),
            tag: is_tag.then(|| name.to_owned()),
            commit,
            time_ms,
            expires_ms: time_ms + i64::from(days) * DAY_MS,
            committer: self.identity.committer.clone(),
            author: self.identity.author.clone(),
        };
        let id = ulid::Ulid::generate().to_string().to_lowercase();
        self.inner
            .store
            .put(&tombstone_key(&id), to_json(&stored))
            .await?;
        Ok(())
    }

    /// Every tombstone, oldest first: its key, and the tombstone or what is
    /// wrong with it.
    pub(super) async fn tombstones(
        &self,
    ) -> Result<Vec<(String, std::result::Result<Tombstone, String>)>> {
        let store = &self.inner.store;
        let mut keys = store.list(RETAINED_PREFIX).await?;
        keys.sort();
        let read: Vec<Option<_>> = futures::stream::iter(keys.into_iter().map(|k| async move {
            // One purged since the listing is simply gone.
            let Some((bytes, _)) = store.get(&k).await? else {
                return Ok::<_, Error>(None);
            };
            let t = decode(&k, &bytes);
            Ok(Some((k, t)))
        }))
        .buffered(32)
        .try_collect()
        .await?;
        Ok(read.into_iter().flatten().collect())
    }

    /// At the end of a GC run: delete the tombstones that expired by `now`,
    /// and those of a commit in `retired`. Only an older GC, which didn't
    /// know tombstones, can have retired one, and it can't come back.
    pub(super) async fn drop_tombstones(&self, now: i64, retired: &HashSet<String>) -> Result<()> {
        for (key, tombstone) in self.tombstones().await? {
            if tombstone
                .is_ok_and(|t| t.expires_ms <= now || retired.contains(&t.commit.to_string()))
            {
                self.inner.store.delete(&key).await?;
            }
        }
        Ok(())
    }

    /// Commits that deleted branches, deleted tags and `reset --hard` left
    /// behind and that are kept for now, newest first. Bring one back with
    /// [`Repository::create_branch`] from its commit.
    pub async fn deleted_branches(&self) -> Result<Vec<Tombstone>> {
        let mut out: Vec<Tombstone> = self
            .tombstones()
            .await?
            .into_iter()
            .filter_map(|(_, t)| t.ok())
            .collect();
        out.sort_by(|a, b| (b.time_ms, &b.id).cmp(&(a.time_ms, &a.id)));
        Ok(out)
    }

    /// Stop keeping a deleted branch's commit before its window ends, for
    /// example when it holds a secret written by mistake. The next `gc` may
    /// then delete its data.
    pub async fn purge_deleted(&self, id: &str) -> Result<()> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::invalid("deleted branch id", id));
        }
        let key = tombstone_key(id);
        let Some((bytes, _)) = self.inner.store.get(&key).await? else {
            return Err(Error::NotFound(format!("deleted branch {id}")));
        };
        self.inner.store.delete(&key).await?;
        // A corrupt one can be purged too; there is no ref to report then.
        if let Ok(t) = decode(&key, &bytes) {
            let what = match t.kind {
                TombstoneKind::DeleteTag => "tag",
                TombstoneKind::Delete | TombstoneKind::ResetHard => "branch",
            };
            self.emit(
                format!("{what}:{}", t.name),
                "purge",
                Some(t.commit),
                None,
                None,
            );
        }
        Ok(())
    }
}
