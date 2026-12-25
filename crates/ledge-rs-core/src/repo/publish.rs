//! Publishing a batch of queued merges (design 0019, "Publish"): rebase
//! each onto the running head in memory, one commit per merge, store every
//! new node and commit in one concurrent round, then move the branch with
//! one compare-and-swap.

use std::collections::BTreeMap;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};

use super::merge::{Decision, PendingCommits, Prepared, decide};
use super::queue::{Batch, Waiting};
use super::{FORMAT, MERGE_ATTEMPTS, Repository, backoff, commit_key, now_ms};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::{CommitId, TreeId};
use crate::model::{BranchState, Commit};
use crate::store::Version;
use crate::tree::TreeBatch;

/// Commits stored at once when a batch is written.
const COMMIT_WRITES: usize = 32;

/// The tip of the chain being built: a commit and what the next merge needs.
#[derive(Clone, Copy)]
struct Tip {
    id: CommitId,
    tree: TreeId,
    generation: u64,
}

/// One member's outcome in an attempt.
enum Outcome {
    /// Its commit, the tip it was built on, and its bytes (to store).
    Built {
        id: CommitId,
        before: CommitId,
        bytes: Bytes,
    },
    Failed(Error),
}

/// What publishing a batch leaves for the queue: the head it published
/// (for the next batch), and merges to queue again (after a back-out).
pub(super) type Published = (Option<(BranchState, Version)>, Vec<Waiting>);

impl Repository {
    /// Publish `batch` into `dest`, answering every member. Retries lost
    /// compare-and-swaps by rebasing the same batch onto the new head.
    pub(super) async fn publish_batch(&self, dest: &str, batch: Batch) -> Published {
        let Batch { members, head } = batch;
        let mut head = head;
        let mut last_err = None;
        // An attempt whose compare-and-swap failed and couldn't be checked:
        // it may have landed, so later attempts look for it first (#370).
        let mut unverified: Option<Unverified> = None;
        for attempt in 0..MERGE_ATTEMPTS {
            if attempt > 0 {
                backoff(attempt).await;
            }
            let (state, version) = match head.take() {
                Some(h) => h,
                None => match self.branch(dest).await {
                    Ok(h) => h,
                    Err(e) => {
                        last_err = Some(e);
                        continue;
                    }
                },
            };
            if let Some(u) = unverified.take() {
                match self.contains(state.commit, u.tip).await {
                    Ok(true) => {
                        return self
                            .finish(dest, members, u.before, (state, version), u.outcomes)
                            .await;
                    }
                    Ok(false) => {} // it didn't land: build again on this head
                    Err(e) => {
                        last_err = Some(e);
                        unverified = Some(u);
                        continue;
                    }
                }
            }
            match self.attempt(dest, &members, &state, &version).await {
                Ok(Attempt::Published(next, outcomes)) => {
                    return self.finish(dest, members, state, next, outcomes).await;
                }
                Ok(Attempt::AllFailed(outcomes)) => {
                    answer(members, outcomes);
                    return (Some((state, version)), Vec::new());
                }
                Ok(Attempt::Lost) => {
                    self.observe_queue(|o, repo| o.cas_retried(repo, dest));
                }
                Ok(Attempt::Unverified(u, e)) => {
                    last_err = Some(e);
                    unverified = Some(u);
                }
                Err(e) => last_err = Some(e),
            }
        }
        // Every member gets the same kind of error (#370): `ConcurrentUpdate`
        // only if every attempt lost (nothing ran), and an outcome unknown
        // if one of them may have landed.
        let why = match (last_err, unverified) {
            (_, Some(_)) => unknown_outcome(format!(
                "publishing merges into {dest} failed, and whether they landed is unknown"
            )),
            (Some(e), None) => e,
            (None, None) => Error::ConcurrentUpdate(dest.into()),
        };
        let mut members = members.into_iter();
        if let Some(first) = members.next() {
            for w in members {
                let _ = w.reply.send(Err(same_kind(&why)));
            }
            let _ = first.reply.send(Err(why));
        }
        (None, Vec::new())
    }

    /// Whether `head` is `tip` or descends from it.
    async fn contains(&self, head: CommitId, tip: CommitId) -> Result<bool> {
        Ok(head == tip || self.merge_base(tip, head).await? == Some(tip))
    }

    /// One attempt: build the chain on `state`, store it, and CAS.
    async fn attempt(
        &self,
        dest: &str,
        members: &[Waiting],
        state: &BranchState,
        version: &Version,
    ) -> Result<Attempt> {
        let head = self.commit_info(state.commit).await?;
        let mut tip = Tip {
            id: state.commit,
            tree: head.tree,
            generation: head.generation,
        };
        let trees = self.inner.trees.batch();
        let mut pending = PendingCommits::new();
        let mut outcomes = Vec::with_capacity(members.len());
        for w in members {
            let built = self.build(&trees, &pending, &w.merge, tip).await;
            outcomes.push(match built {
                Ok((next, id, bytes, commit)) => {
                    let before = tip.id;
                    tip = next;
                    pending.insert(id, commit);
                    Outcome::Built { id, before, bytes }
                }
                Err(e) => Outcome::Failed(e),
            });
        }
        if tip.id == state.commit {
            return Ok(Attempt::AllFailed(outcomes)); // nothing to publish
        }
        // One round: the dirty check, every new node, every new commit.
        let commits: Vec<(CommitId, Bytes)> = outcomes
            .iter()
            .filter_map(|o| match o {
                Outcome::Built { id, bytes, .. } => Some((*id, bytes.clone())),
                Outcome::Failed(_) => None,
            })
            .collect();
        let store_commits =
            futures::stream::iter(commits.into_iter().map(|(id, bytes)| async move {
                self.inner
                    .store
                    .put_if_absent(&commit_key(&id), bytes)
                    .await
            }))
            .buffer_unordered(COMMIT_WRITES)
            .try_collect::<Vec<bool>>();
        let (dirty, _, _) = futures::try_join!(self.is_dirty(state), trees.flush(), store_commits)?;
        if dirty {
            let outcomes = outcomes
                .into_iter()
                .map(|_| Outcome::Failed(Error::DestinationDirty(dest.into())))
                .collect();
            return Ok(Attempt::AllFailed(outcomes));
        }
        let mut next = state.clone();
        next.commit = tip.id;
        next.seq += 1;
        match self.cas_branch(dest, &next, version).await {
            Ok(Some(v)) => Ok(Attempt::Published((next, v), outcomes)),
            Ok(None) => Ok(Attempt::Lost),
            Err(e) => {
                // The put may or may not have been applied: look (design
                // 0019, "Failures"; #270).
                let landed = match self.branch(dest).await {
                    Ok((now, v)) => self.contains(now.commit, tip.id).await.map(|c| (c, now, v)),
                    Err(check) => Err(check),
                };
                match landed {
                    Ok((true, now, v)) => Ok(Attempt::Published((now, v), outcomes)),
                    Ok((false, _, _)) => Err(e),
                    // Couldn't look: the next attempt looks again (#370).
                    Err(_) => Ok(Attempt::Unverified(
                        Unverified {
                            tip: tip.id,
                            before: state.clone(),
                            outcomes,
                        },
                        e,
                    )),
                }
            }
        }
    }

    /// Rebase one merge onto `tip` (design 0019, "Rebase each merge onto the
    /// running head"): its new tip, its commit id and its encoded commit.
    async fn build(
        &self,
        trees: &TreeBatch<'_>,
        pending: &PendingCommits,
        m: &Prepared,
        tip: Tip,
    ) -> Result<(Tip, CommitId, Bytes, Commit)> {
        let tree = if tip.id == m.on {
            m.tree
        } else {
            let base = self
                .merge_base_with(m.src, tip.id, pending)
                .await?
                .ok_or_else(|| {
                    Error::NothingToMerge("the source and the destination share no history".into())
                })?;
            if base == m.src {
                return Err(Error::NothingToMerge(
                    "the destination already contains the source".into(),
                ));
            }
            if base == m.base {
                self.rebase(trees, m, tip.tree).await?
            } else {
                // An earlier merge brought in more of this source's history
                // (rare): merge again from the new base.
                let bc = self.commit_info(base).await?;
                let delta = self.source_changes(bc.tree, m.src_tree).await?;
                let changes = against(trees, &delta, tip.tree, m).await?;
                trees.apply(tip.tree, changes).await?
            }
        };
        let commit = Commit {
            format: FORMAT,
            parents: vec![tip.id, m.src],
            tree,
            generation: tip.generation.max(m.src_generation) + 1,
            message: m.message.clone(),
            committer: m.handle.identity.committer.clone(),
            author: m.handle.identity.author.clone(),
            time_ms: now_ms(),
            metadata: m.metadata.clone(),
            signature: None,
        };
        let (id, bytes, commit) = m.handle.seal_commit(commit);
        let next = Tip {
            id,
            tree,
            generation: commit.generation,
        };
        Ok((next, id, bytes, commit))
    }

    /// The merged tree on a head that moved since the merge was prepared,
    /// built from the smaller side: the head's changes since then, applied
    /// to the prepared tree, or the merge's own changes, applied to the head.
    /// Trees are history-independent, so both give the same tree.
    async fn rebase(&self, trees: &TreeBatch<'_>, m: &Prepared, head: TreeId) -> Result<TreeId> {
        let since = trees.diff(m.on_tree, head).await?;
        if since.len() >= m.delta.len() {
            let changes = against(trees, &m.delta, head, m).await?;
            return trees.apply(head, changes).await;
        }
        // Only paths changed since `on` can decide differently now.
        let mut changes = BTreeMap::new();
        let mut conflicts = Vec::new();
        for c in since {
            let value = match m.delta.get(&c.path) {
                None => Some(c.right),
                Some((base, src)) => {
                    match decide(base.as_ref(), src.as_ref(), c.right.as_ref(), m.strategy) {
                        Decision::Set(v) => Some(v),
                        Decision::Keep => Some(c.right),
                        Decision::Conflict => {
                            conflicts.push(c.path.clone());
                            None
                        }
                    }
                }
            };
            if let Some(v) = value {
                changes.insert(c.path, v);
            }
        }
        if !conflicts.is_empty() {
            return Err(Error::Conflict(conflicts));
        }
        trees.apply(m.tree, changes).await
    }

    /// After a successful compare-and-swap: re-check retirements (design
    /// 0016), then answer every member and report the audit events.
    async fn finish(
        &self,
        dest: &str,
        members: Vec<Waiting>,
        before: BranchState,
        next: (BranchState, Version),
        outcomes: Vec<Outcome>,
    ) -> Published {
        let checks: Vec<Result<bool>> =
            futures::future::join_all(members.iter().zip(&outcomes).map(|(w, o)| async move {
                match o {
                    Outcome::Built { .. } => self.is_retired(w.merge.src).await,
                    Outcome::Failed(_) => Ok(false),
                }
            }))
            .await;
        // Moving the branch back is only safe from this batch's own tip. A
        // head found past it (after an ambiguous compare-and-swap) holds
        // other writers' commits, which moving back would drop (#370).
        let tip = outcomes.iter().rev().find_map(|o| match o {
            Outcome::Built { id, .. } => Some(*id),
            Outcome::Failed(_) => None,
        });
        if checks.iter().any(|r| matches!(r, Ok(true))) && tip == Some(next.0.commit) {
            let undone = self
                .undo_branch_move(dest, &next.0, before)
                .await
                .unwrap_or(false);
            if undone {
                // Back the whole batch out; the collected sources fail, the
                // others go back to the front of the queue.
                let mut requeue = Vec::new();
                for ((w, o), retired) in members.into_iter().zip(outcomes).zip(checks) {
                    match (o, retired) {
                        (Outcome::Failed(e), _) | (Outcome::Built { .. }, Err(e)) => {
                            let _ = w.reply.send(Err(e));
                        }
                        (Outcome::Built { .. }, Ok(true)) => {
                            let _ = w.reply.send(Err(Error::CommitCollected(w.merge.src)));
                        }
                        (Outcome::Built { .. }, Ok(false)) => requeue.push(w),
                    }
                }
                return (None, requeue);
            }
            // Someone moved the branch meanwhile: the batch stays (design
            // 0016's narrow window). The collected sources still fail.
        }
        let mut published = 0;
        for ((w, o), retired) in members.into_iter().zip(outcomes).zip(checks) {
            match (o, retired) {
                // A failed retirement check: the merge is on the branch, but
                // whether its data is whole is unknown. Say so, as a lone
                // merge always has (design 0016).
                (Outcome::Failed(e), _) | (Outcome::Built { .. }, Err(e)) => {
                    let _ = w.reply.send(Err(e));
                }
                (Outcome::Built { .. }, Ok(true)) => {
                    let _ = w.reply.send(Err(Error::CommitCollected(w.merge.src)));
                }
                (Outcome::Built { id, before, .. }, Ok(false)) => {
                    published += 1;
                    let h = &w.merge.handle;
                    let paths = h.observed().then(|| w.merge.changed.clone());
                    h.emit(
                        format!("branch:{dest}"),
                        "merge",
                        Some(before),
                        Some(id),
                        paths,
                    );
                    let waited = w.queued.elapsed();
                    self.observe_queue(|o, repo| o.waited(repo, dest, waited));
                    let _ = w.reply.send(Ok(id));
                }
            }
        }
        self.observe_queue(|o, repo| o.published(repo, dest, published));
        (Some(next), Vec::new())
    }
}

/// A built batch whose compare-and-swap may have landed: its tip, the head
/// it was built on, and its members' outcomes.
struct Unverified {
    tip: CommitId,
    before: BranchState,
    outcomes: Vec<Outcome>,
}

enum Attempt {
    Published((BranchState, Version), Vec<Outcome>),
    /// The compare-and-swap failed, and the branch couldn't be read to see
    /// whether it had been applied anyway.
    Unverified(Unverified, Error),
    /// Nothing was published: every member failed (or the branch is dirty).
    AllFailed(Vec<Outcome>),
    /// The compare-and-swap lost: rebase onto the new head and try again.
    Lost,
}

/// An error that promises nothing about whether the merge landed
/// (`502 storage-error` over HTTP), unlike `ConcurrentUpdate`.
pub(super) fn unknown_outcome(msg: String) -> Error {
    Error::Store(object_store::Error::Generic {
        store: "merge queue",
        source: msg.into(),
    })
}

/// A copy of `e` of the same kind, for each member of a batch that gave up
/// (`Error` isn't `Clone`). The kind decides the HTTP status, the CLI's exit
/// code and the Python exception, so it must survive; the source of a
/// storage error survives as its message.
fn same_kind(e: &Error) -> Error {
    match e {
        Error::Store(_) | Error::Io(_) => unknown_outcome(e.to_string()),
        Error::Corrupt { key, reason } => Error::Corrupt {
            key: key.clone(),
            reason: reason.clone(),
        },
        Error::NotFound(s) => Error::NotFound(s.clone()),
        Error::AlreadyExists(s) => Error::AlreadyExists(s.clone()),
        Error::Invalid { what, value } => Error::Invalid {
            what: what.clone(),
            value: value.clone(),
        },
        Error::ConcurrentUpdate(s) => Error::ConcurrentUpdate(s.clone()),
        Error::NoChanges(s) => Error::NoChanges(s.clone()),
        Error::NothingToMerge(s) => Error::NothingToMerge(s.clone()),
        Error::DestinationDirty(s) => Error::DestinationDirty(s.clone()),
        Error::BranchProtected(s) => Error::BranchProtected(s.clone()),
        Error::Unauthenticated(s) => Error::Unauthenticated(s.clone()),
        Error::Forbidden(s) => Error::Forbidden(s.clone()),
        Error::RangeNotSatisfiable { size } => Error::RangeNotSatisfiable { size: *size },
        Error::Remote {
            status,
            kind,
            detail,
        } => Error::Remote {
            status: *status,
            kind: kind.clone(),
            detail: detail.clone(),
        },
        Error::Conflict(p) => Error::Conflict(p.clone()),
        Error::HeadMoved {
            branch,
            expected,
            head,
            paths,
        } => Error::HeadMoved {
            branch: branch.clone(),
            expected: *expected,
            head: *head,
            paths: paths.clone(),
        },
        Error::CommitCollected(id) => Error::CommitCollected(*id),
    }
}

/// Answer every member with its failure.
fn answer(members: Vec<Waiting>, outcomes: Vec<Outcome>) {
    for (w, o) in members.into_iter().zip(outcomes) {
        let r = match o {
            Outcome::Failed(e) => Err(e),
            Outcome::Built { .. } => unreachable!("nothing was published"),
        };
        let _ = w.reply.send(r);
    }
}

/// A merge's changes against the tree `head`, by the three-way rule.
async fn against(
    trees: &TreeBatch<'_>,
    delta: &BTreeMap<String, (Option<Entry>, Option<Entry>)>,
    head: TreeId,
    m: &Prepared,
) -> Result<BTreeMap<String, Option<Entry>>> {
    let mut changes = BTreeMap::new();
    let mut conflicts = Vec::new();
    for (path, (base, src)) in delta {
        let dest = trees.get(head, path).await?;
        match decide(base.as_ref(), src.as_ref(), dest.as_ref(), m.strategy) {
            Decision::Set(v) => {
                changes.insert(path.clone(), v);
            }
            Decision::Keep => {}
            Decision::Conflict => conflicts.push(path.clone()),
        }
    }
    if conflicts.is_empty() {
        Ok(changes)
    } else {
        Err(Error::Conflict(conflicts))
    }
}
