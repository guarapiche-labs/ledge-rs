//! How two commits relate: their merge base, and how many commits each has
//! that the other doesn't (design 0022).

use std::collections::hash_map::Entry;
use std::collections::{BinaryHeap, HashMap};
use std::future::Future;

use crate::error::Result;
use crate::id::CommitId;

/// How two refs relate, as [`Repo::ahead_behind`](crate::Repo::ahead_behind)
/// counts it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AheadBehind {
    /// Commits reachable from the left ref and not from the right one.
    pub ahead: usize,
    /// Commits reachable from the right ref and not from the left one.
    pub behind: usize,
    /// There were more than `limit` commits on a side: a count equal to the
    /// limit then means "at least".
    pub capped: bool,
    /// The best common ancestor (git's merge base). `None` only if the
    /// histories don't meet, never because of the limit.
    pub merge_base: Option<CommitId>,
}

const LEFT: u8 = 1;
const RIGHT: u8 = 2;

/// Walk both histories from the newest generation down, marking each commit
/// with the sides that reach it. A commit's marks are final when it is
/// popped, because every child has a higher generation. One mark: it counts
/// for that side. Both: it is common, and the first such commit is the merge
/// base.
///
/// `limit` caps the counts, never the search for the merge base. `links`
/// gives a commit's generation and parents.
pub(crate) async fn ahead_behind<F, Fut>(
    left: CommitId,
    right: CommitId,
    limit: usize,
    links: F,
) -> Result<AheadBehind>
where
    F: Fn(CommitId) -> Fut,
    Fut: Future<Output = Result<(u64, Vec<CommitId>)>>,
{
    let mut out = AheadBehind::default();
    let mut marks: HashMap<CommitId, u8> = HashMap::new();
    let mut heap: BinaryHeap<(u64, CommitId)> = BinaryHeap::new();
    let mut parents_of: HashMap<CommitId, Vec<CommitId>> = HashMap::new();
    // Commits in the heap with one mark: while there are any, there is
    // something left to count or to meet.
    let mut one_sided = 0usize;
    let mut reached = vec![(left, LEFT), (right, RIGHT)];
    loop {
        for (id, mark) in reached.drain(..) {
            match marks.entry(id) {
                Entry::Occupied(mut known) => {
                    let before = *known.get();
                    known.insert(before | mark);
                    if before != LEFT | RIGHT && before | mark == LEFT | RIGHT {
                        one_sided -= 1;
                    }
                }
                Entry::Vacant(new) => {
                    new.insert(mark);
                    let (generation, parents) = links(id).await?;
                    parents_of.insert(id, parents);
                    heap.push((generation, id));
                    one_sided += usize::from(mark != LEFT | RIGHT);
                }
            }
        }
        if one_sided == 0 && out.merge_base.is_some() {
            return Ok(out);
        }
        let Some((_, id)) = heap.pop() else {
            return Ok(out); // the histories don't meet
        };
        let mark = marks[&id];
        if mark == LEFT | RIGHT {
            out.merge_base.get_or_insert(id);
        } else {
            one_sided -= 1;
            let side = if mark == LEFT {
                &mut out.ahead
            } else {
                &mut out.behind
            };
            if *side == limit {
                out.capped = true;
            } else {
                *side += 1;
            }
        }
        let parents = parents_of.remove(&id).unwrap_or_default();
        reached.extend(parents.into_iter().map(|p| (p, mark)));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    use super::*;

    /// A history in memory: commit `i` has parents with lower numbers.
    struct Dag(BTreeMap<CommitId, (u64, Vec<CommitId>)>, Vec<CommitId>);

    impl Dag {
        fn new(parents: &[Vec<usize>]) -> Self {
            let mut dag = Self(BTreeMap::new(), Vec::new());
            for (i, ps) in parents.iter().enumerate() {
                let id = CommitId::of(&i.to_le_bytes());
                let ps: Vec<CommitId> = ps.iter().map(|p| dag.1[*p]).collect();
                let generation = 1 + ps.iter().map(|p| dag.0[p].0).max().unwrap_or(0);
                dag.0.insert(id, (generation, ps));
                dag.1.push(id);
            }
            dag
        }

        fn random(seed: u64, n: usize) -> Self {
            let mut rng = StdRng::seed_from_u64(seed);
            let parents: Vec<Vec<usize>> = (0..n)
                .map(|i| match rng.random_range(0..10u8) {
                    _ if i == 0 => vec![],
                    0 if i > 5 => vec![], // another root
                    1..=3 if i > 1 => {
                        let a = rng.random_range(0..i);
                        let b = rng.random_range(0..i);
                        if a == b { vec![a] } else { vec![a, b] }
                    }
                    _ => vec![rng.random_range(i.saturating_sub(4)..i)],
                })
                .collect();
            Self::new(&parents)
        }

        fn ancestors(&self, id: CommitId) -> HashSet<CommitId> {
            let mut out = HashSet::new();
            let mut stack = vec![id];
            while let Some(id) = stack.pop() {
                if out.insert(id) {
                    stack.extend(&self.0[&id].1);
                }
            }
            out
        }

        /// By definition: set differences of the two ancestries.
        fn expected(&self, a: CommitId, b: CommitId, limit: usize) -> AheadBehind {
            let (l, r) = (self.ancestors(a), self.ancestors(b));
            let (ahead, behind) = (l.difference(&r).count(), r.difference(&l).count());
            AheadBehind {
                ahead: ahead.min(limit),
                behind: behind.min(limit),
                capped: ahead > limit || behind > limit,
                merge_base: l
                    .intersection(&r)
                    .copied()
                    .max_by_key(|c| (self.0[c].0, *c)),
            }
        }

        async fn walk(&self, a: CommitId, b: CommitId, limit: usize) -> AheadBehind {
            ahead_behind(a, b, limit, |id| async move { Ok(self.0[&id].clone()) })
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn equals_the_definition_on_random_histories() {
        let mut capped = 0;
        for seed in 0..60 {
            let dag = Dag::random(seed, 40);
            for &a in &dag.1 {
                for &b in &dag.1 {
                    for limit in [0, 1, 3, 1000] {
                        let want = dag.expected(a, b, limit);
                        assert_eq!(dag.walk(a, b, limit).await, want, "seed {seed}");
                        capped += usize::from(want.capped);
                    }
                }
            }
        }
        assert!(capped > 1000);
    }

    /// Gian's counterexample in the review of design 0022: two commits ahead
    /// with a limit of 1 must still find the merge base.
    #[tokio::test]
    async fn a_limit_never_hides_the_merge_base() {
        // 0 <- 1 <- 2 (the branch), 0 <- 3 (main)
        let dag = Dag::new(&[vec![], vec![0], vec![1], vec![0]]);
        let got = dag.walk(dag.1[2], dag.1[3], 1).await;
        assert_eq!((got.ahead, got.behind, got.capped), (1, 1, true));
        assert_eq!(got.merge_base, Some(dag.1[0]));
        // Exactly at the limit isn't capped.
        let got = dag.walk(dag.1[2], dag.1[3], 2).await;
        assert_eq!((got.ahead, got.behind, got.capped), (2, 1, false));
    }

    /// Merging main into a branch: it is no longer behind, and main's
    /// commits don't count as the branch's own.
    #[tokio::test]
    async fn merging_back_is_not_behind() {
        // main: 0 <- 1 <- 2; branch: 0 <- 3 <- 4 (merges 2)
        let dag = Dag::new(&[vec![], vec![0], vec![1], vec![0], vec![3, 2]]);
        let got = dag.walk(dag.1[4], dag.1[2], 1000).await;
        assert_eq!((got.ahead, got.behind), (2, 0));
        assert_eq!(got.merge_base, Some(dag.1[2]));
    }
}
