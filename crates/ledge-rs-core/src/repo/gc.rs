//! Garbage collection of data objects and staging tokens.
//!
//! See design note 0001, "Garbage collection". Collected:
//! - **data objects** (`data/…`) that no reachable commit and no live staged
//!   record references, and that are older than the grace period. Data
//!   addresses are unique per upload and never deduplicated. Only a
//!   metadata-only copy (`fs.rs`) re-references an old address, and it
//!   validates after writing that its source still holds it (design 0006).
//! - **staging tokens** that no branch references, once they have been seen
//!   dead for at least the grace period. A token can be old yet alive (an
//!   idle branch), so the grace period counts from death, not birth: each run
//!   records first-seen-dead times in `_ledge/gc/dead-tokens.json` (updated by
//!   compare-and-swap). Dead tokens never become referenced again, and
//!   writers that hit one retry on the current token.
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

/// Everything found live so far. Marking only ever adds, so marking again
/// after refs moved (on top of earlier marks) is always safe.
#[derive(Default)]
struct Marks {
    roots: HashSet<CommitId>,
    tokens: HashSet<String>,
    commits: HashSet<CommitId>,
    leaves: HashSet<TreeId>,
    live: HashSet<String>,
}

const DEAD_TOKENS_KEY: &str = "_ledge/gc/dead-tokens.json";

/// First time each unreferenced staging token was seen by GC (Unix ms).
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct DeadTokens {
    tokens: std::collections::BTreeMap<String, i64>,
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

    /// Add everything reachable from `states` and `tags` to `m`. Commits and
    /// leaves already marked are skipped, so re-marking is incremental.
    async fn gc_mark_into(
        &self,
        m: &mut Marks,
        states: &[BranchState],
        tags: &[CommitId],
    ) -> Result<()> {
        let new_roots: Vec<CommitId> = states
            .iter()
            .map(|s| s.commit)
            .chain(tags.iter().copied())
            .collect();
        m.roots.extend(new_roots.iter().copied());
        let new_tokens: Vec<String> = states
            .iter()
            .flat_map(BranchState::tokens)
            .filter(|t| m.tokens.insert(t.clone()))
            .collect();

        // Newly reachable commits and their trees.
        let mut stack = new_roots;
        let mut trees: HashSet<TreeId> = HashSet::new();
        while let Some(id) = stack.pop() {
            if !m.commits.insert(id) {
                continue;
            }
            let c = self.commit_info(id).await?;
            trees.insert(c.tree);
            stack.extend(c.parents);
        }

        // Their not-yet-seen leaves -> live data addresses.
        let trees_api = &self.inner.trees;
        let mut new_leaves: Vec<TreeId> = Vec::new();
        for t in trees {
            for r in trees_api.leaf_refs(t).await? {
                if m.leaves.insert(r.id) {
                    new_leaves.push(r.id);
                }
            }
        }
        let nodes: Vec<_> =
            futures::stream::iter(new_leaves.into_iter().map(|id| trees_api.load(id)))
                .buffer_unordered(32)
                .try_collect()
                .await?;
        for n in nodes {
            if let Node::Leaf(entries) = &*n {
                m.live
                    .extend(entries.iter().map(|(_, e)| e.address.clone()));
            }
        }

        // Newly referenced staging tokens keep their data too.
        for e in self.read_staged(&new_tokens).await?.into_values().flatten() {
            m.live.insert(e.address);
        }
        Ok(())
    }

    /// Merge `dead` into the persisted first-seen-dead map (keeping the
    /// earliest time per token, forgetting tokens that no longer exist) and
    /// return it. A dry run reads but does not write.
    async fn gc_record_dead_tokens(
        &self,
        dead: &HashMap<String, Vec<String>>,
        now: i64,
        dry_run: bool,
    ) -> Result<std::collections::BTreeMap<String, i64>> {
        let store = &self.inner.store;
        for _ in 0..16 {
            let current = store.get(DEAD_TOKENS_KEY).await?;
            let mut state: DeadTokens = match &current {
                Some((b, _)) => {
                    serde_json::from_slice(b).map_err(|e| Error::corrupt(DEAD_TOKENS_KEY, e))?
                }
                None => DeadTokens::default(),
            };
            state.tokens.retain(|t, _| dead.contains_key(t));
            for t in dead.keys() {
                state.tokens.entry(t.clone()).or_insert(now);
            }
            if dry_run {
                return Ok(state.tokens);
            }
            let bytes = bytes::Bytes::from(serde_json::to_vec(&state).expect("serializable"));
            let written = match &current {
                Some((_, v)) => store
                    .put_if_match(DEAD_TOKENS_KEY, bytes, v)
                    .await?
                    .is_some(),
                None => store.put_if_absent(DEAD_TOKENS_KEY, bytes).await?,
            };
            if written {
                return Ok(state.tokens);
            }
        }
        Err(Error::ConcurrentUpdate("gc state".into()))
    }

    /// Delete unreferenced data objects and staging tokens older than
    /// `opts.grace` (see the module docs for what is and is not collected).
    pub async fn gc(&self, opts: GcOptions) -> Result<GcReport> {
        let grace_ms = i64::try_from(opts.grace.as_millis()).unwrap_or(i64::MAX);
        let mut report = GcReport {
            dry_run: opts.dry_run,
            ..GcReport::default()
        };

        // 1. Candidates are listed *before* the refs are read. A token that
        //    exists now but is unreferenced by refs read later is truly dead
        //    (tokens never come back); anything created later is not a candidate.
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
        let data = self.inner.store.list_meta("data").await?;

        // 2. Mark from the refs. If they moved meanwhile, also mark from the
        //    new refs (marks only grow). Then proceed: never give up.
        let mut marks = Marks::default();
        let (mut states, mut tags) = self.gc_snapshot().await?;
        for _ in 0..5 {
            self.gc_mark_into(&mut marks, &states, &tags).await?;
            let (s2, t2) = self.gc_snapshot().await?;
            if s2 == states && t2 == tags {
                break;
            }
            report.rescans += 1;
            (states, tags) = (s2, t2);
        }
        report.roots = marks.roots.len();
        report.commits = marks.commits.len();
        report.leaves_scanned = marks.leaves.len();
        report.live_data = marks.live.len();
        let now = now_ms();

        let dead: HashMap<String, Vec<String>> = by_token
            .into_iter()
            .filter(|(t, _)| !marks.tokens.contains(t))
            .collect();
        let first_seen = self.gc_record_dead_tokens(&dead, now, opts.dry_run).await?;
        let mut doomed: Vec<String> = Vec::new();
        for (token, keys) in dead {
            let seen = first_seen.get(&token).copied().unwrap_or(now);
            if now - seen >= grace_ms {
                report.tokens_deleted += 1;
                report.records_deleted += keys.len();
                doomed.extend(keys);
            }
        }

        // Data objects: unreferenced and old.
        for (key, size, modified) in data {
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
