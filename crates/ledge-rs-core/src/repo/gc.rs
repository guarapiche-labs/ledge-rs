//! Garbage collection of data objects and staging tokens.
//!
//! See design note 0001, "Garbage collection". Collected:
//! - **data objects** (`data/…`) that no reachable commit and no live staged
//!   record references, and that are older than the grace period. Data
//!   addresses are unique per upload and never deduplicated, so an
//!   unreferenced old object cannot be revived by a concurrent writer.
//! - **staging tokens** that no branch references and whose ULID is older
//!   than the grace period. Tokens never become referenced again once
//!   dropped, and writers that hit a dropped token retry on the current one.
//!
//! Not collected (yet): tree nodes and commits. They are content-addressed,
//! so a commit being built may reuse an "unreachable" node without rewriting
//! it, and S3 has no compare-then-delete to make that safe.
//!
//! Reachability is every commit reachable from any branch or tag, i.e. the
//! whole history is retained. The ref snapshot is re-checked before deleting;
//! if refs moved, marking is repeated.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures::{StreamExt, TryStreamExt};

use super::{Repository, now_ms};
use crate::error::{Error, Result};
use crate::id::{CommitId, TreeId};
use crate::model::BranchState;
use crate::tree::Node;

const DELETE_CONCURRENCY: usize = 64;

/// Options for [`Repository::gc`].
#[derive(Clone, Copy, Debug)]
pub struct GcOptions {
    /// Only objects and tokens older than this are deleted. Must exceed the
    /// longest upload-to-commit delay of any client (e.g. `upload` followed
    /// later by `commit_changes`).
    pub grace: Duration,
    /// Report what would be deleted without deleting anything.
    pub dry_run: bool,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            grace: Duration::from_hours(24),
            dry_run: true,
        }
    }
}

/// What a GC run found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Branches and tags used as roots.
    pub roots: usize,
    /// Reachable commits.
    pub commits: usize,
    /// Distinct leaves read to find live data.
    pub leaves_scanned: usize,
    /// Distinct live data addresses (committed or staged).
    pub live_data: usize,
    /// Data objects deleted (or that would be, in a dry run).
    pub data_deleted: usize,
    /// Bytes of those data objects.
    pub data_bytes_deleted: u64,
    /// Unreferenced data objects kept because they are younger than the grace period.
    pub data_kept_young: usize,
    /// Unreferenced staging tokens deleted.
    pub tokens_deleted: usize,
    /// Staged records deleted with them.
    pub records_deleted: usize,
    /// Times marking was repeated because refs moved during the run.
    pub rescans: usize,
    /// `true` if nothing was deleted.
    pub dry_run: bool,
}

#[derive(Default)]
struct Marks {
    roots: Vec<CommitId>,
    tokens: HashSet<String>,
    commits: usize,
    leaves: usize,
    live: HashSet<String>,
}

fn token_age_ms(token: &str, now: i64) -> Option<i64> {
    let u = ulid::Ulid::from_string(&token.to_ascii_uppercase()).ok()?;
    Some(now - i64::try_from(u.timestamp_ms()).ok()?)
}

impl Repository {
    async fn gc_snapshot(&self) -> Result<(Vec<BranchState>, Vec<CommitId>)> {
        let mut states = Vec::new();
        for name in self.branches().await? {
            if let Some((s, _)) = self.read_branch(&name).await? {
                states.push(s);
            }
        }
        let tags = self.tags().await?.into_iter().map(|(_, c)| c).collect();
        Ok((states, tags))
    }

    async fn gc_mark(&self, states: &[BranchState], tags: &[CommitId]) -> Result<Marks> {
        let mut m = Marks {
            roots: states
                .iter()
                .map(|s| s.commit)
                .chain(tags.iter().copied())
                .collect(),
            tokens: states.iter().flat_map(BranchState::tokens).collect(),
            ..Marks::default()
        };

        // Reachable commits and their trees.
        let mut seen: HashSet<CommitId> = HashSet::new();
        let mut stack = m.roots.clone();
        let mut trees: HashSet<TreeId> = HashSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let c = self.commit_info(id).await?;
            trees.insert(c.tree);
            stack.extend(c.parents);
        }
        m.commits = seen.len();

        // Distinct leaves of all reachable trees -> live data addresses.
        let trees_api = &self.inner.trees;
        let mut leaves: HashSet<TreeId> = HashSet::new();
        for t in trees {
            for r in trees_api.leaf_refs(t).await? {
                leaves.insert(r.id);
            }
        }
        m.leaves = leaves.len();
        let nodes: Vec<_> = futures::stream::iter(leaves.into_iter().map(|id| trees_api.load(id)))
            .buffer_unordered(32)
            .try_collect()
            .await?;
        for n in nodes {
            if let Node::Leaf(entries) = &*n {
                m.live
                    .extend(entries.iter().map(|(_, e)| e.address.clone()));
            }
        }

        // Live staged records keep their data too.
        let tokens: Vec<String> = m.tokens.iter().cloned().collect();
        for (_, e) in self.read_staged(&tokens).await? {
            if let Some(e) = e {
                m.live.insert(e.address);
            }
        }
        Ok(m)
    }

    /// Delete unreferenced data objects and staging tokens older than
    /// `opts.grace` (see the module docs for what is and is not collected).
    pub async fn gc(&self, opts: GcOptions) -> Result<GcReport> {
        let grace_ms = i64::try_from(opts.grace.as_millis()).unwrap_or(i64::MAX);
        let mut report = GcReport {
            dry_run: opts.dry_run,
            ..GcReport::default()
        };

        // Mark, then confirm refs did not move; otherwise mark again.
        let (mut states, mut tags) = self.gc_snapshot().await?;
        let marks = loop {
            let marks = self.gc_mark(&states, &tags).await?;
            let (s2, t2) = self.gc_snapshot().await?;
            if s2 == states && t2 == tags {
                break marks;
            }
            report.rescans += 1;
            if report.rescans > 5 {
                return Err(Error::ConcurrentUpdate("gc: refs keep moving".into()));
            }
            (states, tags) = (s2, t2);
        };
        report.roots = marks.roots.len();
        report.commits = marks.commits;
        report.leaves_scanned = marks.leaves;
        report.live_data = marks.live.len();
        let now = now_ms();

        // Staging tokens: unreferenced and old.
        let mut by_token: HashMap<String, Vec<String>> = HashMap::new();
        for key in self.inner.store.list("_ledge/staging").await? {
            if let Some(token) = key
                .strip_prefix("_ledge/staging/")
                .and_then(|r| r.split('/').next())
            {
                by_token
                    .entry(token.to_owned())
                    .or_default()
                    .push(key.clone());
            }
        }
        let mut doomed: Vec<String> = Vec::new();
        for (token, keys) in by_token {
            let old = token_age_ms(&token, now).is_some_and(|age| age >= grace_ms);
            if !marks.tokens.contains(&token) && old {
                report.tokens_deleted += 1;
                report.records_deleted += keys.len();
                doomed.extend(keys);
            }
        }

        // Data objects: unreferenced and old.
        for (key, size, modified) in self.inner.store.list_meta("data").await? {
            if marks.live.contains(&key) {
                continue;
            }
            if now - modified >= grace_ms {
                report.data_deleted += 1;
                report.data_bytes_deleted += size;
                doomed.push(key);
            } else {
                report.data_kept_young += 1;
            }
        }

        if !opts.dry_run {
            let store = &self.inner.store;
            futures::stream::iter(
                doomed
                    .into_iter()
                    .map(|k| async move { store.delete(&k).await }),
            )
            .buffer_unordered(DELETE_CONCURRENCY)
            .try_collect::<Vec<()>>()
            .await?;
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::token_age_ms;

    #[test]
    fn token_age_from_ulid() {
        let t = ulid::Ulid::new().to_string().to_lowercase();
        let age = token_age_ms(&t, super::now_ms()).unwrap();
        assert!((0..5_000).contains(&age));
        assert_eq!(token_age_ms("not-a-ulid", 0), None);
    }
}
