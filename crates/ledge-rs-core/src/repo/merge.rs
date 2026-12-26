//! Diff and merge: the tree diff between two refs, the merge base, and the
//! three-way merge by whole paths (design 0001, "Merge").
//!
//! A merge is **prepared** here, by its caller and concurrently with other
//! merges: resolve the source, compute the base and the source's changes,
//! check them against the destination head and build the merged tree. It is
//! then **published** through the branch's merge queue (design 0019,
//! `queue.rs` and `publish.rs`), which rebases it onto the head of the
//! moment and gives it its own commit.

use std::collections::{BTreeMap, BinaryHeap, HashMap};

use super::{MergeOptions, MergeStrategy, Repository};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::{CommitId, TreeId};
use crate::model::Commit;
use crate::tree::Change;

/// Commits a batch built and hasn't stored yet, by id.
pub(super) type PendingCommits = HashMap<CommitId, Commit>;

/// A merge ready to publish: what it changes, and the tree it built
/// against the head it saw (`on`).
pub(super) struct Prepared {
    /// The caller's handle: its identity goes on the commit and the audit event.
    pub(super) handle: Repository,
    pub(super) src: CommitId,
    pub(super) src_generation: u64,
    pub(super) src_tree: TreeId,
    pub(super) base: CommitId,
    /// What the source changed since `base`: path → (base entry, source entry).
    pub(super) delta: BTreeMap<String, (Option<Entry>, Option<Entry>)>,
    /// The head it was prepared against, that head's tree, and the merged tree.
    pub(super) on: CommitId,
    pub(super) on_tree: TreeId,
    pub(super) tree: TreeId,
    /// The paths it sets (for the audit event).
    pub(super) changed: Vec<String>,
    pub(super) strategy: MergeStrategy,
    pub(super) message: String,
    pub(super) metadata: BTreeMap<String, String>,
}

impl Prepared {
    /// Its size in the queue's limits: the paths the source changed.
    pub(super) fn paths(&self) -> usize {
        self.delta.len().max(1)
    }
}

/// What a merge does to one path the source changed.
pub(super) enum Decision {
    /// Set the path to this (`None` deletes it).
    Set(Option<Entry>),
    /// Leave the destination as it is.
    Keep,
    /// Both sides changed it differently, and the strategy is `fail`.
    Conflict,
}

/// The three-way rule for one path the source changed (design 0001).
pub(super) fn decide(
    base: Option<&Entry>,
    src: Option<&Entry>,
    dest: Option<&Entry>,
    strategy: MergeStrategy,
) -> Decision {
    let same = |a: Option<&Entry>, b: Option<&Entry>| match (a, b) {
        (Some(a), Some(b)) => a.same_as(b),
        (None, None) => true,
        _ => false,
    };
    if same(dest, base) {
        Decision::Set(src.cloned()) // unchanged on the destination: take the source
    } else if same(dest, src) {
        Decision::Keep // changed the same way on both sides
    } else {
        match strategy {
            MergeStrategy::Fail => Decision::Conflict,
            MergeStrategy::SourceWins => Decision::Set(src.cloned()),
            MergeStrategy::DestWins => Decision::Keep,
        }
    }
}

impl Repository {
    /// Committed differences between two refs (uncommitted changes are ignored).
    pub async fn diff(&self, left: &str, right: &str) -> Result<Vec<Change>> {
        let (l, r) = futures::try_join!(self.resolve(left), self.resolve(right))?;
        let (lc, rc) = futures::try_join!(self.commit_info(l), self.commit_info(r))?;
        self.inner.trees.diff(lc.tree, rc.tree).await
    }

    /// Best common ancestor of two commits (highest generation; one of them
    /// if there are several, as in criss-cross histories).
    pub async fn merge_base(&self, a: CommitId, b: CommitId) -> Result<Option<CommitId>> {
        self.merge_base_with(a, b, &PendingCommits::new()).await
    }

    /// How many commits `left` and `right` each have that the other doesn't,
    /// and their merge base: see [`Repo::ahead_behind`](crate::Repo::ahead_behind).
    pub async fn ahead_behind(
        &self,
        left: &str,
        right: &str,
        limit: usize,
    ) -> Result<super::AheadBehind> {
        let (l, r) = (self.resolve(left).await?, self.resolve(right).await?);
        super::relation::ahead_behind(l, r, limit, |id| async move {
            let c = self.commit_info(id).await?;
            Ok((c.generation, c.parents))
        })
        .await
    }

    /// [`merge_base`](Self::merge_base), also over commits a batch built and
    /// hasn't stored yet (design 0019). They are never put in the shared
    /// cache: it is bounded, and may refuse or evict any entry.
    pub(super) async fn merge_base_with(
        &self,
        a: CommitId,
        b: CommitId,
        pending: &PendingCommits,
    ) -> Result<Option<CommitId>> {
        const A: u8 = 1;
        const B: u8 = 2;
        if a == b {
            return Ok(Some(a));
        }
        let info = |id: CommitId| async move {
            match pending.get(&id) {
                Some(c) => Ok((c.generation, c.parents.clone())),
                None => self
                    .commit_info(id)
                    .await
                    .map(|c| (c.generation, c.parents)),
            }
        };
        let mut flags: HashMap<CommitId, u8> = HashMap::new();
        let mut heap = BinaryHeap::new();
        for (id, f) in [(a, A), (b, B)] {
            let (generation, _) = info(id).await?;
            *flags.entry(id).or_default() |= f;
            heap.push((generation, id));
        }
        while let Some((_, id)) = heap.pop() {
            let f = flags[&id];
            if f == A | B {
                return Ok(Some(id));
            }
            let (_, parents) = info(id).await?;
            for p in parents {
                let pf = flags.entry(p).or_default();
                if *pf | f != *pf {
                    *pf |= f;
                    let (generation, _) = info(p).await?;
                    heap.push((generation, p));
                }
            }
        }
        Ok(None)
    }

    /// Merge `source` (any ref) into branch `dest`, creating a merge commit
    /// whose parents are `[dest head, source]`.
    ///
    /// Three-way merge over the merge base, by whole paths (design note,
    /// "Merge"). Concurrent merges into the same branch are queued and
    /// published in batches, each keeping its own commit (design 0019);
    /// if `dest` moves meanwhile, the merge is rebased onto its new head.
    pub async fn merge(&self, source: &str, dest: &str, opts: &MergeOptions) -> Result<CommitId> {
        let prepared = self.prepare_merge(source, dest, opts).await?;
        self.enqueue(dest, prepared).await
    }

    /// Everything a merge needs before it waits for its turn: errors that
    /// don't depend on the turn (an unknown source, a dirty destination,
    /// nothing to merge, a conflict with the current head) come out here.
    async fn prepare_merge(
        &self,
        source: &str,
        dest: &str,
        opts: &MergeOptions,
    ) -> Result<Prepared> {
        let (src, named) = self.resolve_named(source).await?;
        if !named {
            self.ensure_not_retired(src).await?;
        }
        let (state, _) = self.branch(dest).await?;
        if self.is_dirty(&state).await? {
            return Err(Error::DestinationDirty(dest.into()));
        }
        let head = state.commit;
        let base = self.merge_base(src, head).await?.ok_or_else(|| {
            Error::NothingToMerge(format!("{source} and {dest} share no history"))
        })?;
        if base == src {
            return Err(Error::NothingToMerge(format!(
                "{dest} already contains {source}"
            )));
        }
        let (base_commit, src_commit, head_commit) = futures::try_join!(
            self.commit_info(base),
            self.commit_info(src),
            self.commit_info(head)
        )?;
        let delta = self
            .source_changes(base_commit.tree, src_commit.tree)
            .await?;
        let changes = self
            .three_way(
                base_commit.tree,
                src_commit.tree,
                head_commit.tree,
                opts.strategy,
            )
            .await?;
        let paths = changes.keys().cloned().collect();
        let tree = self.inner.trees.apply(head_commit.tree, changes).await?;
        let message = if opts.message.is_empty() {
            format!("Merge {source} into {dest}")
        } else {
            opts.message.clone()
        };
        Ok(Prepared {
            handle: self.clone(),
            src,
            src_generation: src_commit.generation,
            src_tree: src_commit.tree,
            base,
            delta,
            on: head,
            on_tree: head_commit.tree,
            tree,
            changed: paths,
            strategy: opts.strategy,
            message,
            metadata: opts.metadata.clone(),
        })
    }

    /// What the source changed since the base: path → (base, source).
    pub(super) async fn source_changes(
        &self,
        base: TreeId,
        src: TreeId,
    ) -> Result<BTreeMap<String, (Option<Entry>, Option<Entry>)>> {
        Ok(self
            .inner
            .trees
            .diff(base, src)
            .await?
            .into_iter()
            .map(|c| (c.path, (c.left, c.right)))
            .collect())
    }

    /// Changes to apply to the destination tree. Rules (per path, by identity):
    /// unchanged on one side -> take the other; changed the same way -> keep;
    /// changed differently (incl. change vs delete) -> conflict / strategy.
    pub(super) async fn three_way(
        &self,
        base: TreeId,
        src: TreeId,
        dst: TreeId,
        strategy: MergeStrategy,
    ) -> Result<BTreeMap<String, Option<Entry>>> {
        let trees = &self.inner.trees;
        let (by_source, by_dest) =
            futures::try_join!(trees.diff(base, src), trees.diff(base, dst))?;
        let by_dest: HashMap<String, Option<Entry>> =
            by_dest.into_iter().map(|c| (c.path, c.right)).collect();
        let mut out = BTreeMap::new();
        let mut conflicts = Vec::new();
        for c in by_source {
            // A path the destination didn't change is as in the base.
            let theirs = by_dest.get(&c.path).map_or(c.left.as_ref(), Option::as_ref);
            match decide(c.left.as_ref(), c.right.as_ref(), theirs, strategy) {
                Decision::Set(v) => {
                    out.insert(c.path, v);
                }
                Decision::Keep => {}
                Decision::Conflict => conflicts.push(c.path),
            }
        }
        if conflicts.is_empty() {
            Ok(out)
        } else {
            Err(Error::Conflict(conflicts))
        }
    }
}
