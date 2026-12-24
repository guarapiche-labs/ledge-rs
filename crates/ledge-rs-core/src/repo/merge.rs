//! Diff and merge: the tree diff between two refs, the merge base, and the
//! three-way merge by whole paths (design 0001, "Merge").

use std::collections::{BTreeMap, BinaryHeap, HashMap};

use super::{FORMAT, MERGE_ATTEMPTS, MergeOptions, MergeStrategy, Repository, backoff, now_ms};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::{CommitId, TreeId};
use crate::model::Commit;
use crate::tree::Change;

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
        const A: u8 = 1;
        const B: u8 = 2;
        if a == b {
            return Ok(Some(a));
        }
        let mut flags: HashMap<CommitId, u8> = HashMap::new();
        let mut heap = BinaryHeap::new();
        for (id, f) in [(a, A), (b, B)] {
            let c = self.commit_info(id).await?;
            *flags.entry(id).or_default() |= f;
            heap.push((c.generation, id));
        }
        while let Some((_, id)) = heap.pop() {
            let f = flags[&id];
            if f == A | B {
                return Ok(Some(id));
            }
            let c = self.commit_info(id).await?;
            for p in c.parents {
                let pf = flags.entry(p).or_default();
                if *pf | f != *pf {
                    *pf |= f;
                    let pc = self.commit_info(p).await?;
                    heap.push((pc.generation, p));
                }
            }
        }
        Ok(None)
    }

    /// Merge `source` (any ref) into branch `dest`, creating a merge commit
    /// whose parents are `[dest head, source]`.
    ///
    /// Three-way merge over the merge base, by whole paths (design note,
    /// "Merge"). Retries automatically if `dest` moves while merging.
    pub async fn merge(&self, source: &str, dest: &str, opts: &MergeOptions) -> Result<CommitId> {
        let (src, named) = self.resolve_named(source).await?;
        if !named {
            self.ensure_not_retired(src).await?;
        }
        for attempt in 0..MERGE_ATTEMPTS {
            if attempt > 0 {
                backoff(attempt).await;
            }
            let (state, version) = self.branch(dest).await?;
            if !self.uncommitted(dest).await?.is_empty() {
                return Err(Error::DestinationDirty(dest.into()));
            }
            let dest_head = state.commit;
            let base = self.merge_base(src, dest_head).await?.ok_or_else(|| {
                Error::NothingToMerge(format!("{source} and {dest} share no history"))
            })?;
            if base == src {
                return Err(Error::NothingToMerge(format!(
                    "{dest} already contains {source}"
                )));
            }
            let (bc, sc, dc) = futures::try_join!(
                self.commit_info(base),
                self.commit_info(src),
                self.commit_info(dest_head)
            )?;
            let changes = self
                .three_way(bc.tree, sc.tree, dc.tree, opts.strategy)
                .await?;
            let changed_paths: Option<Vec<String>> =
                self.observed().then(|| changes.keys().cloned().collect());
            let tree = self.inner.trees.apply(dc.tree, changes).await?;
            let message = if opts.message.is_empty() {
                format!("Merge {source} into {dest}")
            } else {
                opts.message.clone()
            };
            let id = self
                .write_commit(Commit {
                    format: FORMAT,
                    parents: vec![dest_head, src],
                    tree,
                    generation: dc.generation.max(sc.generation) + 1,
                    message,
                    committer: self.identity.committer.clone(),
                    author: self.identity.author.clone(),
                    time_ms: now_ms(),
                    metadata: opts.metadata.clone(),
                    signature: None,
                })
                .await?;
            let mut next = state.clone();
            next.commit = id;
            next.seq += 1;
            if self.cas_branch(dest, &next, &version).await?.is_some() {
                // Re-check after writing: GC may have retired the source
                // meanwhile (design 0016). If so, move `dest` back.
                if self.is_retired(src).await? {
                    self.undo_branch_move(dest, &next, state).await?;
                    return Err(Error::CommitCollected(src));
                }
                let before = Some(dest_head);
                self.emit(
                    format!("branch:{dest}"),
                    "merge",
                    before,
                    Some(id),
                    changed_paths,
                );
                return Ok(id);
            }
            // dest moved: recompute against its new head.
        }
        Err(Error::ConcurrentUpdate(dest.into()))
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
        let (ds, dd) = futures::try_join!(trees.diff(base, src), trees.diff(base, dst))?;
        let dd: HashMap<String, Option<Entry>> =
            dd.into_iter().map(|c| (c.path, c.right)).collect();
        let mut out = BTreeMap::new();
        let mut conflicts = Vec::new();
        for c in ds {
            match dd.get(&c.path) {
                None => {
                    out.insert(c.path, c.right);
                }
                Some(d) => {
                    let same = match (&c.right, d) {
                        (Some(a), Some(b)) => a.same_as(b),
                        (None, None) => true,
                        _ => false,
                    };
                    if same {
                        continue;
                    }
                    match strategy {
                        MergeStrategy::Fail => conflicts.push(c.path),
                        MergeStrategy::SourceWins => {
                            out.insert(c.path, c.right);
                        }
                        MergeStrategy::DestWins => {}
                    }
                }
            }
        }
        if conflicts.is_empty() {
            Ok(out)
        } else {
            Err(Error::Conflict(conflicts))
        }
    }
}
