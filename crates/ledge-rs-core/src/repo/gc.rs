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
//!
//! Retired commits (design 0016, #385): before deleting any data, GC claims
//! every unreachable commit that references a doomed data object by writing a
//! `Claiming` marker under `_ledge/gc/retired/` (escalating any overlapping
//! run's `Claiming` marker to permanent `Retired`). It then re-reads the refs
//! and spares anything that became live again: claims for still-losing commits
//! are finalized to permanent 0-byte `Retired`, while claims for spared commits
//! are transitioned to `Released` (never deleted). Only then does GC delete.
//! Ref writers (`create_branch`, `create_tag`, `reset_hard`, `merge`, `revert`)
//! treat `Claiming` and `Retired` as collected and back out, while `Absent` and
//! `Released` stay usable. A deleted branch stays recoverable until GC deletes
//! any of its data.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures::{StreamExt, TryStreamExt};

use super::{
    MAX_ATTEMPTS, RETIRED_PREFIX, Repository, RetiredMarker, STAGING_COMPACT_PREFIX, backoff,
    decode_retired_marker, new_token, now_ms, retired_key,
};
use crate::error::{Error, Result};
use crate::id::{CommitId, TreeId};
use crate::model::BranchState;
use crate::store::Version;
use crate::tree::Node;

const DELETE_CONCURRENCY: usize = 64;

/// Commits and tree nodes read at once while marking.
const SCAN_CONCURRENCY: usize = 64;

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
    /// Unreachable commits retired because they lose data in this run
    /// (design 0016); in a dry run, those that would be.
    pub commits_retired: usize,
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
    /// Tree nodes of every level whose whole subtree is accounted for in
    /// `live`, so a tree that shares them is not walked into them again.
    nodes: HashSet<TreeId>,
    /// How many of `nodes` are leaves.
    leaves: usize,
    live: HashSet<String>,
}

/// What marking needs of a commit: its parents and its tree.
type CommitLinks = HashMap<CommitId, (Vec<CommitId>, TreeId)>;

const DEAD_TOKENS_KEY: &str = "_ledge/gc/dead-tokens.json";

/// First time each unreferenced staging token was seen by GC (Unix ms).
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct DeadTokens {
    tokens: std::collections::BTreeMap<String, i64>,
}

/// Whether any leaf under `id` holds a doomed address. A node in neither map
/// is live, and loses nothing. Answers are kept in `loses`, so shared
/// subtrees are looked at once; the recursion is as deep as the tree.
fn subtree_loses(
    id: TreeId,
    inner: &HashMap<TreeId, Vec<TreeId>>,
    loses: &mut HashMap<TreeId, bool>,
) -> bool {
    if let Some(known) = loses.get(&id) {
        return *known;
    }
    let Some(children) = inner.get(&id) else {
        return false;
    };
    let any = children.iter().any(|c| subtree_loses(*c, inner, loses));
    loses.insert(id, any);
    any
}

/// Outcome of claiming a commit's marker in GC Step 4 (design 0016, #385).
enum Claim {
    /// This run moved the marker to `Claiming { run }` and holds its version.
    Owned(Version),
    /// The marker is permanently `Retired` (pre-existing or escalated on overlap).
    Permanent,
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

    /// Read the listed commits (keys under `_ledge/commits`), many at once.
    /// Following parents can only read a linear history one commit at a
    /// time, since a parent is known once its child is read; the listing
    /// names them all (design 0027, part 1).
    ///
    /// A commit that can't be read is left out: it may be unreachable, and
    /// then it doesn't matter. If it is reachable, marking reads it again
    /// and fails there.
    async fn gc_read_commits(&self, keys: &[String], retired: &HashSet<String>) -> CommitLinks {
        let ids: Vec<CommitId> = keys
            .iter()
            .filter_map(|k| k.rsplit('/').next())
            .filter(|name| !retired.contains(*name))
            .filter_map(|name| name.parse().ok())
            .collect();
        futures::stream::iter(ids.into_iter().map(|id| async move {
            let c = self.commit_info(id).await.ok()?;
            Some((id, (c.parents, c.tree)))
        }))
        .buffer_unordered(SCAN_CONCURRENCY)
        .filter_map(std::future::ready)
        .collect()
        .await
    }

    /// Walk the trees under `roots`, level by level, many nodes at once.
    /// `enter` says whether to read a node (and then its subtree); `visit`
    /// gets each node read.
    async fn gc_walk(
        &self,
        roots: impl IntoIterator<Item = TreeId>,
        mut enter: impl FnMut(TreeId) -> bool,
        mut visit: impl FnMut(TreeId, &Node),
    ) -> Result<()> {
        let trees = &self.inner.trees;
        let mut level: Vec<TreeId> = roots.into_iter().filter(|id| enter(*id)).collect();
        while !level.is_empty() {
            let mut below = Vec::new();
            let mut nodes = futures::stream::iter(
                level
                    .into_iter()
                    .map(|id| async move { trees.load(id).await.map(|n| (id, n)) }),
            )
            .buffer_unordered(SCAN_CONCURRENCY);
            while let Some((id, node)) = nodes.try_next().await? {
                visit(id, &node);
                if let Node::Inner { children, .. } = &*node {
                    below.extend(children.iter().map(|c| c.id).filter(|c| enter(*c)));
                }
            }
            level = below;
        }
        Ok(())
    }

    /// Add everything reachable from `states` and `tags` to `m`. Commits and
    /// tree nodes already marked are skipped, so re-marking is incremental.
    /// An error leaves `m` incomplete: the run must stop.
    async fn gc_mark_into(
        &self,
        m: &mut Marks,
        links: &mut CommitLinks,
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
            let (parents, tree) = match links.entry(id) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => {
                    // Made after the listing.
                    let c = self.commit_info(id).await?;
                    new.insert((c.parents, c.tree))
                }
            };
            trees.insert(*tree);
            stack.extend(parents.iter().copied());
        }

        // Their nodes not seen yet -> live data addresses.
        let Marks {
            nodes,
            leaves,
            live,
            ..
        } = &mut *m;
        self.gc_walk(
            trees,
            |id| nodes.insert(id),
            |_, node| {
                if let Node::Leaf(entries) = node {
                    *leaves += 1;
                    live.extend(entries.iter().map(|(_, e)| e.address.clone()));
                }
            },
        )
        .await?;

        // Newly referenced staging tokens keep their data too: every record
        // of every token. Each token is read on its own, because reading
        // several merges them by path, and one branch's uncommitted file
        // would hide another's at the same path (#389).
        for token in &new_tokens {
            let records = self.read_staged_raw(std::slice::from_ref(token)).await?;
            m.live
                .extend(records.into_values().flatten().map(|e| e.address));
        }
        Ok(())
    }

    /// Claim `id`'s marker for `run_id` before re-reading refs (design 0016,
    /// #385). Escalates an overlapping run's `Claiming` marker to permanent
    /// `Retired` (0 bytes) so no writer can slip past either run.
    async fn gc_claim_marker(&self, id: CommitId, run_id: &str) -> Result<Claim> {
        let store = &self.inner.store;
        let key = retired_key(&id);
        let claiming = RetiredMarker::Claiming {
            run: run_id.to_owned(),
        }
        .encode();
        let retired = RetiredMarker::Retired.encode();
        for attempt in 0..MAX_ATTEMPTS {
            if attempt > 0 {
                backoff(attempt - 1).await;
            }
            if let Some(ver) = store.put_if_absent_version(&key, claiming.clone()).await? {
                return Ok(Claim::Owned(ver));
            }
            let Some((bytes, ver)) = store.get(&key).await? else {
                continue;
            };
            match decode_retired_marker(&bytes, &key)? {
                RetiredMarker::Retired => return Ok(Claim::Permanent),
                RetiredMarker::Released => {
                    if let Some(new_ver) = store.put_if_match(&key, claiming.clone(), &ver).await? {
                        return Ok(Claim::Owned(new_ver));
                    }
                }
                RetiredMarker::Claiming { .. } => {
                    // Another GC run overlaps on this commit: escalate to
                    // permanent Retired so no writer can slip past either run.
                    if store
                        .put_if_match(&key, retired.clone(), &ver)
                        .await?
                        .is_some()
                    {
                        return Ok(Claim::Permanent);
                    }
                }
            }
        }
        Err(Error::ConcurrentUpdate(format!("retired marker {id}")))
    }

    /// Best-effort release of claims owned by this run before returning an
    /// error prior to Step 6 deletion. Ignores CAS conflicts (an overlapping
    /// run escalated the marker) and store errors.
    async fn gc_release_owned_best_effort(&self, claims: Vec<(CommitId, Claim)>) {
        let store = &self.inner.store;
        let released = RetiredMarker::Released.encode();
        futures::stream::iter(claims.into_iter().filter_map(|(id, claim)| match claim {
            Claim::Owned(ver) => Some((id, ver)),
            Claim::Permanent => None,
        }))
        .for_each_concurrent(DELETE_CONCURRENCY, |(id, ver)| {
            let released = released.clone();
            async move {
                let _ = store.put_if_match(&retired_key(&id), released, &ver).await;
            }
        })
        .await;
    }

    /// Re-read refs after claiming (Step 5); if refs moved, incrementally
    /// re-mark, shrink `doomed`, and return which `condemned` commits still
    /// lose data.
    async fn gc_still_losing(
        &self,
        condemned: &[CommitId],
        (states, tags): (&[BranchState], &[CommitId]),
        (marks, links): (&mut Marks, &mut CommitLinks),
        doomed: &mut HashMap<String, u64>,
        report: &mut GcReport,
    ) -> Result<HashSet<CommitId>> {
        let (s2, t2) = self.gc_snapshot().await?;
        if s2 == states && t2 == tags {
            return Ok(condemned.iter().copied().collect());
        }
        report.rescans += 1;
        self.gc_mark_into(marks, links, &s2, &t2).await?;
        doomed.retain(|k, _| !marks.live.contains(k));
        let remaining: Vec<CommitId> = condemned
            .iter()
            .copied()
            .filter(|id| !marks.commits.contains(id))
            .collect();
        Ok(self
            .gc_losing_commits(remaining, (marks, links), doomed)
            .await?
            .into_iter()
            .collect())
    }

    /// Finalize claims for commits still losing data to permanent 0-byte
    /// `Retired`, and transition spared claims to `Released` (never deleting
    /// markers). Returns how many commits ended up permanently retired.
    async fn gc_settle_claims(
        &self,
        claims: Vec<(CommitId, Claim)>,
        still_losing: &HashSet<CommitId>,
    ) -> Result<usize> {
        let store = &self.inner.store;
        let released = RetiredMarker::Released.encode();
        let retired = RetiredMarker::Retired.encode();
        let outcomes: Vec<bool> = futures::stream::iter(claims.into_iter().map(|(id, claim)| {
            let key = retired_key(&id);
            let losing = still_losing.contains(&id);
            let released = released.clone();
            let retired = retired.clone();
            async move {
                match (losing, claim) {
                    (true, Claim::Owned(ver)) => {
                        // A CAS conflict means another run escalated it to Retired.
                        let _ = store.put_if_match(&key, retired, &ver).await?;
                        Ok::<bool, Error>(true)
                    }
                    (false, Claim::Owned(ver)) => {
                        // A CAS conflict means another run escalated it to Retired.
                        Ok(store.put_if_match(&key, released, &ver).await?.is_none())
                    }
                    (_, Claim::Permanent) => Ok(true),
                }
            }
        }))
        .buffer_unordered(DELETE_CONCURRENCY)
        .try_collect()
        .await?;
        Ok(outcomes.into_iter().filter(|&retired| retired).count())
    }

    /// Claim every unreachable commit that loses data (design 0016, #385),
    /// re-read the refs, keep any data that became live again, and settle each
    /// claim to `Retired` or `Released`. A dry run only counts.
    async fn gc_retire(
        &self,
        (all_commits, retired): (&[String], &HashSet<String>),
        (states, tags): (&[BranchState], &[CommitId]),
        (marks, links): (&mut Marks, &mut CommitLinks),
        doomed: &mut HashMap<String, u64>,
        dry_run: bool,
        report: &mut GcReport,
    ) -> Result<()> {
        let condemned = self
            .gc_condemned(all_commits, retired, (marks, links), doomed)
            .await?;
        if dry_run {
            report.commits_retired = condemned.len();
            return Ok(());
        }
        let run_id = new_token();
        let results: Vec<(CommitId, Result<Claim>)> =
            futures::stream::iter(condemned.iter().copied().map(|id| {
                let run_id = &run_id;
                async move { (id, self.gc_claim_marker(id, run_id).await) }
            }))
            .buffer_unordered(DELETE_CONCURRENCY)
            .collect()
            .await;
        let mut claims = Vec::with_capacity(results.len());
        let mut first_err = None;
        for (id, res) in results {
            match res {
                Ok(claim) => claims.push((id, claim)),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if let Some(e) = first_err {
            self.gc_release_owned_best_effort(claims).await;
            return Err(e);
        }
        let still_losing = match self
            .gc_still_losing(&condemned, (states, tags), (marks, links), doomed, report)
            .await
        {
            Ok(set) => set,
            Err(e) => {
                self.gc_release_owned_best_effort(claims).await;
                return Err(e);
            }
        };
        report.commits_retired = self.gc_settle_claims(claims, &still_losing).await?;
        Ok(())
    }

    /// Unreachable, not yet retired commits that reference any doomed data
    /// object (design 0016).
    async fn gc_condemned(
        &self,
        all_commits: &[String],
        retired: &HashSet<String>,
        (marks, links): (&Marks, &mut CommitLinks),
        doomed: &HashMap<String, u64>,
    ) -> Result<Vec<CommitId>> {
        let ids: Vec<CommitId> = all_commits
            .iter()
            .filter_map(|k| k.rsplit('/').next())
            .filter(|name| !retired.contains(*name))
            .filter_map(|name| name.parse::<CommitId>().ok())
            .filter(|id| !marks.commits.contains(id))
            .collect();
        self.gc_losing_commits(ids, (marks, links), doomed).await
    }

    /// Subset of `ids` that reference any doomed data object. Subtrees already
    /// marked live only hold live addresses, so they are skipped; other nodes
    /// are read once per call.
    async fn gc_losing_commits(
        &self,
        ids: impl IntoIterator<Item = CommitId>,
        (marks, links): (&Marks, &mut CommitLinks),
        doomed: &HashMap<String, u64>,
    ) -> Result<Vec<CommitId>> {
        let mut candidates: Vec<(CommitId, TreeId)> = Vec::new();
        for id in ids {
            let tree = match links.get(&id) {
                Some((_, tree)) => *tree,
                None => self.commit_info(id).await?.tree,
            };
            candidates.push((id, tree));
        }
        // Each node outside the live trees: its children, or, for a leaf,
        // whether it holds a doomed address.
        let mut inner: HashMap<TreeId, Vec<TreeId>> = HashMap::new();
        let mut loses: HashMap<TreeId, bool> = HashMap::new();
        let mut seen: HashSet<TreeId> = HashSet::new();
        self.gc_walk(
            candidates.iter().map(|(_, tree)| *tree),
            |id| !marks.nodes.contains(&id) && seen.insert(id),
            |id, node| match node {
                Node::Leaf(entries) => {
                    let any = entries.iter().any(|(_, e)| doomed.contains_key(&e.address));
                    loses.insert(id, any);
                }
                Node::Inner { children, .. } => {
                    inner.insert(id, children.iter().map(|c| c.id).collect());
                }
            },
        )
        .await?;
        Ok(candidates
            .into_iter()
            .filter(|(_, tree)| subtree_loses(*tree, &inner, &mut loses))
            .map(|(id, _)| id)
            .collect())
    }

    /// Merge `dead` into the persisted first-seen-dead map (keeping the
    /// earliest time per token, forgetting tokens that no longer exist) and
    /// return it. A dry run reads but does not write.
    async fn gc_record_dead_tokens(
        &self,
        dead: &HashSet<String>,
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
            state.tokens.retain(|t, _| dead.contains(t));
            for t in dead {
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

    /// Commits already permanently retired (0-byte `Retired` markers only;
    /// `Claiming` and `Released` markers must not be skipped).
    async fn gc_retired_set(&self) -> Result<HashSet<String>> {
        Ok(self
            .inner
            .store
            .list_meta(RETIRED_PREFIX)
            .await?
            .into_iter()
            .filter(|(_, size, _)| *size == 0)
            .filter_map(|(k, _, _)| k.rsplit('/').next().map(str::to_owned))
            .collect())
    }

    /// List keys under `prefix` grouped by the first path component after `prefix/`.
    async fn gc_list_by_token(&self, prefix: &str) -> Result<HashMap<String, Vec<String>>> {
        let slash = format!("{prefix}/");
        let mut by_token: HashMap<String, Vec<String>> = HashMap::new();
        for key in self.inner.store.list(prefix).await? {
            if let Some(token) = key.strip_prefix(&slash).and_then(|r| r.split('/').next()) {
                by_token.entry(token.to_owned()).or_default().push(key);
            }
        }
        Ok(by_token)
    }

    /// Collect dead raw and compacted token keys, track first-seen times, and
    /// return keys whose grace period has elapsed.
    async fn gc_collect_dead_tokens(
        &self,
        (by_token, compact_by_token): (HashMap<String, Vec<String>>, HashMap<String, Vec<String>>),
        live_tokens: &HashSet<String>,
        (now, grace_ms, dry_run): (i64, i64, bool),
        report: &mut GcReport,
    ) -> Result<Vec<String>> {
        let mut dead: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
        for (t, keys) in by_token {
            if !live_tokens.contains(&t) {
                dead.entry(t).or_default().0 = keys;
            }
        }
        for (t, keys) in compact_by_token {
            if !live_tokens.contains(&t) {
                dead.entry(t).or_default().1 = keys;
            }
        }
        let dead_ids: HashSet<String> = dead.keys().cloned().collect();
        let first_seen = self.gc_record_dead_tokens(&dead_ids, now, dry_run).await?;
        let mut doomed: Vec<String> = Vec::new();
        for (token, (raw_keys, compact_keys)) in dead {
            let seen = first_seen.get(&token).copied().unwrap_or(now);
            if now - seen >= grace_ms {
                report.tokens_deleted += 1;
                report.records_deleted += raw_keys.len();
                doomed.extend(raw_keys);
                doomed.extend(compact_keys);
            }
        }
        Ok(doomed)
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
        let by_token = self.gc_list_by_token("_ledge/staging").await?;
        let compact_by_token = self.gc_list_by_token(STAGING_COMPACT_PREFIX).await?;
        let data = self.inner.store.list_meta("data").await?;
        // Every commit, and those already retired (design 0016).
        let all_commits = self.inner.store.list("_ledge/commits").await?;
        let retired = self.gc_retired_set().await?;

        // 2. Mark from the refs. If they moved meanwhile, also mark from the
        //    new refs (marks only grow). Then proceed: never give up.
        let mut marks = Marks::default();
        let mut links = self.gc_read_commits(&all_commits, &retired).await;
        let (mut states, mut tags) = self.gc_snapshot().await?;
        for _ in 0..5 {
            self.gc_mark_into(&mut marks, &mut links, &states, &tags)
                .await?;
            let (s2, t2) = self.gc_snapshot().await?;
            if s2 == states && t2 == tags {
                break;
            }
            report.rescans += 1;
            (states, tags) = (s2, t2);
        }
        report.roots = marks.roots.len();
        report.commits = marks.commits.len();
        report.leaves_scanned = marks.leaves;
        report.live_data = marks.live.len();
        let now = now_ms();

        let mut doomed = self
            .gc_collect_dead_tokens(
                (by_token, compact_by_token),
                &marks.tokens,
                (now, grace_ms, opts.dry_run),
                &mut report,
            )
            .await?;

        // Data objects: unreferenced and old.
        let mut doomed_data: HashMap<String, u64> = HashMap::new();
        for (key, size, modified) in data {
            if marks.live.contains(&key) {
                continue;
            }
            if now - modified >= grace_ms {
                doomed_data.insert(key, size);
            } else {
                report.data_kept_young += 1;
            }
        }

        // 3. Retire the unreachable commits that lose data, before deleting
        //    any (design 0016).
        if !doomed_data.is_empty() {
            self.gc_retire(
                (&all_commits, &retired),
                (&states, &tags),
                (&mut marks, &mut links),
                &mut doomed_data,
                opts.dry_run,
                &mut report,
            )
            .await?;
        }
        for (key, size) in doomed_data {
            report.data_deleted += 1;
            report.data_bytes_deleted += size;
            doomed.push(key);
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
