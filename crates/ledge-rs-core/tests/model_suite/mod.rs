//! A repository against a model: a repository as plain maps (every commit a whole
//! `path -> content` map, every branch a head plus its uncommitted writes),
//! driven by the same random operations. After each one, the result and every
//! view of the repository must agree.
//!
//! It found that moving a directory into its parent could fail on itself (#394).
//!
//! Shared by core's `model.rs` (embedded) and the client's `model.rs` (over
//! HTTP). More seeds: `MODEL_SEED=1000 MODEL_SEEDS=3000`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{
    Change, CommitId, CopyOptions, Error, ExpectedHead, MergeOptions, MergeStrategy, ObjectOptions,
    Repo, ResetScope,
};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

/// Few paths, nested and with shared prefixes, so operations collide. One is
/// hard to put in a URL.
const PATHS: [&str; 14] = [
    "a/b/b/x",
    "a/b/x",
    "a/b/y",
    "a/x",
    "a/y",
    "ab/x",
    "b/x",
    "b/y",
    "c",
    "c.d/x",
    "c/x",
    "c/y/z",
    "x",
    "ü %2F?#&+=.csv",
];
const DIRS: [&str; 7] = ["a/", "a/b/", "a/b/b/", "ab/", "b/", "c/", "c/y/"];

type Tree = BTreeMap<String, String>;

#[derive(Clone)]
struct ModelCommit {
    parents: Vec<CommitId>,
    generation: u64,
    tree: Tree,
}

#[derive(Clone)]
struct ModelBranch {
    head: CommitId,
    /// Written since the last commit: `None` is a delete.
    staged: BTreeMap<String, Option<String>>,
}

struct Model {
    commits: BTreeMap<CommitId, ModelCommit>,
    branches: BTreeMap<String, ModelBranch>,
}

fn plain() -> ObjectOptions {
    ObjectOptions::default()
}

/// What an operation should do.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Done; a number where the operation returns one.
    Done(usize),
    NoChanges,
    NothingToMerge,
    Dirty,
    Conflict(Vec<String>),
    HeadMoved(Vec<String>),
    NotFound,
    Invalid,
}

fn outcome<T>(r: Result<T, Error>, n: impl Fn(&T) -> usize) -> Outcome {
    match r {
        Ok(v) => Outcome::Done(n(&v)),
        Err(Error::NoChanges(_)) => Outcome::NoChanges,
        Err(Error::NothingToMerge(_)) => Outcome::NothingToMerge,
        Err(Error::DestinationDirty(_)) => Outcome::Dirty,
        Err(Error::Conflict(p)) => Outcome::Conflict(p),
        Err(Error::HeadMoved { paths, .. }) => Outcome::HeadMoved(paths),
        Err(Error::NotFound(_)) => Outcome::NotFound,
        Err(Error::Invalid { .. }) => Outcome::Invalid,
        Err(e) => panic!("unexpected error: {e:?}"),
    }
}

fn overlay(tree: &Tree, changes: &BTreeMap<String, Option<String>>) -> Tree {
    let mut out = tree.clone();
    for (p, v) in changes {
        match v {
            Some(v) => out.insert(p.clone(), v.clone()),
            None => out.remove(p),
        };
    }
    out
}

/// `path -> (left, right)` for every path that differs.
type Diff = BTreeMap<String, (Option<String>, Option<String>)>;

fn diff(left: &Tree, right: &Tree) -> Diff {
    let paths: BTreeSet<&String> = left.keys().chain(right.keys()).collect();
    paths
        .into_iter()
        .filter(|p| left.get(*p) != right.get(*p))
        .map(|p| (p.clone(), (left.get(p).cloned(), right.get(p).cloned())))
        .collect()
}

/// The three-way rule of design 0001.
fn three_way(base: &Tree, src: &Tree, dest: &Tree, s: MergeStrategy) -> Result<Tree, Vec<String>> {
    let mut out = dest.clone();
    let mut conflicts = Vec::new();
    for (p, (was, now)) in diff(base, src) {
        let theirs = dest.get(&p).cloned();
        if theirs == now {
            continue;
        }
        if theirs != was {
            match s {
                MergeStrategy::Fail => {
                    conflicts.push(p);
                    continue;
                }
                MergeStrategy::DestWins => continue,
                MergeStrategy::SourceWins => {}
            }
        }
        match now {
            Some(v) => out.insert(p, v),
            None => out.remove(&p),
        };
    }
    if conflicts.is_empty() {
        Ok(out)
    } else {
        Err(conflicts)
    }
}

impl Model {
    fn tree(&self, id: CommitId) -> &Tree {
        &self.commits[&id].tree
    }

    fn view(&self, b: &str) -> Tree {
        let b = &self.branches[b];
        overlay(self.tree(b.head), &b.staged)
    }

    fn dirty(&self, b: &str) -> bool {
        self.view(b) != *self.tree(self.branches[b].head)
    }

    fn ancestors(&self, id: CommitId) -> BTreeSet<CommitId> {
        let mut out = BTreeSet::new();
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            if out.insert(id) {
                stack.extend(&self.commits[&id].parents);
            }
        }
        out
    }

    fn merge_base(&self, a: CommitId, b: CommitId) -> CommitId {
        let (a, b) = (self.ancestors(a), self.ancestors(b));
        *a.intersection(&b)
            .max_by_key(|c| (self.commits[*c].generation, **c))
            .unwrap()
    }

    /// Record the commit the repository just made on `branch`.
    fn committed(&mut self, branch: &str, id: CommitId, parents: Vec<CommitId>, tree: Tree) {
        let generation = 1 + parents
            .iter()
            .map(|p| self.commits[p].generation)
            .max()
            .unwrap();
        self.commits.insert(
            id,
            ModelCommit {
                parents,
                generation,
                tree,
            },
        );
        self.branches.get_mut(branch).unwrap().head = id;
    }
}

struct Pair {
    repo: Arc<dyn Repo>,
    model: Model,
    rng: StdRng,
    /// What was done, for the message of a failed check.
    log: Vec<String>,
}

impl Pair {
    /// `repo` is new and empty, and its `main` accepts direct writes.
    async fn new(repo: Arc<dyn Repo>, seed: u64) -> Self {
        let root = repo.resolve("main").await.unwrap();
        let model = Model {
            commits: BTreeMap::from([(
                root,
                ModelCommit {
                    parents: vec![],
                    generation: 1,
                    tree: Tree::new(),
                },
            )]),
            branches: BTreeMap::from([(
                "main".to_owned(),
                ModelBranch {
                    head: root,
                    staged: BTreeMap::new(),
                },
            )]),
        };
        Self {
            repo,
            model,
            rng: StdRng::seed_from_u64(seed),
            log: Vec::new(),
        }
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.rng.random_range(0..from.len())].clone()
    }

    fn branch(&mut self) -> String {
        let names: Vec<String> = self.model.branches.keys().cloned().collect();
        self.pick(&names)
    }

    fn commit(&mut self) -> CommitId {
        let ids: Vec<CommitId> = self.model.commits.keys().copied().collect();
        self.pick(&ids)
    }

    fn expect(&self, got: &Outcome, want: &Outcome) {
        assert_eq!(got, want, "{}", self.log.join("\n"));
    }

    #[allow(clippy::too_many_lines, clippy::many_single_char_names)] // one arm per operation
    async fn step(&mut self, n: usize) {
        let b = self.branch();
        let path = self.pick(&PATHS);
        // A small alphabet, so writing the same content again is common.
        let content = format!("v{}", self.rng.random_range(0..4));
        let strategy = self.pick(&[
            MergeStrategy::Fail,
            MergeStrategy::SourceWins,
            MergeStrategy::DestWins,
        ]);
        match self.rng.random_range(0..26u8) {
            0..=6 => {
                self.log.push(format!("put {b} {path} {content}"));
                self.repo
                    .put(&b, path, Bytes::from(content.clone()), &plain())
                    .await
                    .unwrap();
                self.stage(&b, path, Some(content));
            }
            7..=8 => {
                self.log.push(format!("delete {b} {path}"));
                self.repo.delete(&b, path).await.unwrap();
                self.stage(&b, path, None);
            }
            9..=11 => {
                self.log.push(format!("commit {b}"));
                let res = self.repo.commit(&b, "c", BTreeMap::new(), None).await;
                let (head, tree) = (self.model.branches[&b].head, self.model.view(&b));
                if self.model.dirty(&b) {
                    self.expect(&outcome(res, |_| 0), &Outcome::Done(0));
                    let id = self.repo.resolve(&b).await.unwrap();
                    self.model.committed(&b, id, vec![head], tree);
                } else {
                    self.expect(&outcome(res, |_| 0), &Outcome::NoChanges);
                }
                self.model.branches.get_mut(&b).unwrap().staged.clear();
            }
            12 => {
                let changes: BTreeMap<String, Option<String>> = (0..3)
                    .map(|_| {
                        let v = format!("v{}", self.rng.random_range(0..4));
                        let keep = self.rng.random_range(0..3u8) > 0;
                        (self.pick(&PATHS).to_owned(), keep.then_some(v))
                    })
                    .collect();
                // Based on some commit, often not the head (design 0017).
                let head = self.model.branches[&b].head;
                let base = self.commit();
                let expected = self.pick(&[
                    ExpectedHead::Any,
                    ExpectedHead::Paths(head),
                    ExpectedHead::Paths(base),
                    ExpectedHead::Exact(head),
                    ExpectedHead::Exact(base),
                ]);
                self.log
                    .push(format!("commit_changes {b} {changes:?} {expected:?}"));
                let mut entries = BTreeMap::new();
                for (p, v) in &changes {
                    let e = match v {
                        Some(v) => Some(
                            self.repo
                                .upload(Bytes::from(v.clone()), &plain())
                                .await
                                .unwrap(),
                        ),
                        None => None,
                    };
                    entries.insert(p.clone(), e);
                }
                let res = self
                    .repo
                    .commit_changes(&b, entries, expected, "cc", BTreeMap::new(), None)
                    .await;
                let tree = overlay(self.model.tree(head), &changes);
                let moved = match expected {
                    ExpectedHead::Exact(base) if base != head => Some(Vec::new()),
                    ExpectedHead::Paths(base) => {
                        let since = diff(self.model.tree(base), self.model.tree(head));
                        let paths: Vec<String> = changes
                            .keys()
                            .filter(|p| since.contains_key(*p))
                            .cloned()
                            .collect();
                        (!paths.is_empty()).then_some(paths)
                    }
                    _ => None,
                };
                if let Some(paths) = moved {
                    self.expect(&outcome(res, |_| 0), &Outcome::HeadMoved(paths));
                } else if tree == *self.model.tree(head) {
                    self.expect(&outcome(res, |_| 0), &Outcome::NoChanges);
                } else {
                    self.expect(&outcome(res, |_| 0), &Outcome::Done(0));
                    let id = self.repo.resolve(&b).await.unwrap();
                    self.model.committed(&b, id, vec![head], tree);
                }
            }
            13 if self.model.branches.len() < 5 => {
                let name = format!("b{n}");
                self.log.push(format!("branch {name} from {b}"));
                self.repo.create_branch(&name, &b).await.unwrap();
                let head = self.model.branches[&b].head;
                self.model.branches.insert(
                    name,
                    ModelBranch {
                        head,
                        staged: BTreeMap::new(),
                    },
                );
            }
            14 if b != "main" => {
                self.log.push(format!("delete branch {b}"));
                self.repo.delete_branch(&b).await.unwrap();
                self.model.branches.remove(&b);
            }
            13..=17 => {
                let src = self.branch();
                self.log.push(format!("merge {src} into {b} {strategy:?}"));
                let opts = MergeOptions {
                    strategy,
                    ..MergeOptions::default()
                };
                let res = outcome(self.repo.merge(&src, &b, &opts, None).await, |_| 0);
                let (s, d) = (self.model.branches[&src].head, self.model.branches[&b].head);
                let base = self.model.merge_base(s, d);
                let m = &self.model;
                if m.dirty(&b) {
                    self.expect(&res, &Outcome::Dirty);
                } else if base == s {
                    self.expect(&res, &Outcome::NothingToMerge);
                } else {
                    match three_way(m.tree(base), m.tree(s), m.tree(d), strategy) {
                        Err(paths) => self.expect(&res, &Outcome::Conflict(paths)),
                        Ok(tree) => {
                            self.expect(&res, &Outcome::Done(0));
                            let id = self.repo.resolve(&b).await.unwrap();
                            self.model.committed(&b, id, vec![d, s], tree);
                        }
                    }
                }
            }
            18 => {
                let id = self.commit();
                self.log.push(format!("revert {id} on {b}"));
                let c = self.model.commits[&id].clone();
                let parent = (c.parents.len() == 2).then(|| self.rng.random_range(1..3usize));
                let res = self.repo.revert(&b, &id.to_string(), parent, None).await;
                let res = outcome(res, |_| 0);
                let head = self.model.branches[&b].head;
                if c.parents.is_empty() {
                    return self.expect(&res, &Outcome::Invalid);
                }
                if self.model.dirty(&b) {
                    return self.expect(&res, &Outcome::Dirty);
                }
                let to = c.parents[parent.unwrap_or(1) - 1];
                let m = &self.model;
                match three_way(&c.tree, m.tree(to), m.tree(head), MergeStrategy::Fail) {
                    Err(paths) => self.expect(&res, &Outcome::Conflict(paths)),
                    Ok(tree) if tree == *m.tree(head) => self.expect(&res, &Outcome::NoChanges),
                    Ok(tree) => {
                        self.expect(&res, &Outcome::Done(0));
                        let id = self.repo.resolve(&b).await.unwrap();
                        self.model.committed(&b, id, vec![head], tree);
                    }
                }
            }
            19 => {
                let id = self.commit();
                self.log.push(format!("reset --hard {b} {id}"));
                self.repo.reset_hard(&b, &id.to_string()).await.unwrap();
                let m = self.model.branches.get_mut(&b).unwrap();
                m.head = id;
                m.staged.clear();
            }
            20 => {
                let dir = self.pick(&DIRS);
                let scope = self.pick(&[
                    ResetScope::All,
                    ResetScope::Path(path.into()),
                    ResetScope::Prefix(dir.into()),
                ]);
                self.log.push(format!("reset {b} {scope:?}"));
                self.repo.reset(&b, scope.clone()).await.unwrap();
                let staged = &mut self.model.branches.get_mut(&b).unwrap().staged;
                staged.retain(|p, _| match &scope {
                    ResetScope::All => false,
                    ResetScope::Path(x) => p != x,
                    ResetScope::Prefix(x) => !p.starts_with(x.as_str()),
                });
            }
            21 => {
                let dir = self.pick(&DIRS);
                self.log.push(format!("rm -r {b} {dir}"));
                let res = self.repo.delete_prefix(&b, dir).await;
                let gone: Vec<String> = self
                    .model
                    .view(&b)
                    .into_keys()
                    .filter(|p| p.starts_with(dir))
                    .collect();
                self.expect(&outcome(res, |n| *n), &Outcome::Done(gone.len()));
                for p in gone {
                    self.stage(&b, &p, None);
                }
            }
            _ => self.copy_or_move(&b).await,
        }
    }

    async fn copy_or_move(&mut self, b: &str) {
        let recursive = self.rng.random_range(0..2u8) == 0;
        let from_set: &[&str] = if recursive { &DIRS } else { &PATHS };
        let (src, dst) = (self.pick(from_set), self.pick(from_set));
        let moving = self.rng.random_range(0..2u8) == 0;
        // A copy may read another ref.
        let source_ref = (!moving && self.rng.random_range(0..2u8) == 0).then(|| self.branch());
        self.log.push(format!(
            "{} {b} {src} {dst} from {source_ref:?}",
            if moving { "mv" } else { "cp" }
        ));
        let res = if moving {
            self.repo.rename(b, src, dst, recursive).await
        } else {
            let opts = CopyOptions {
                source_ref: source_ref.clone(),
                recursive,
            };
            self.repo.copy(b, src, dst, &opts).await
        };
        let res = outcome(res, |n| *n);
        if src == dst || (recursive && dst.starts_with(src)) {
            return self.expect(&res, &Outcome::Invalid);
        }
        let from = self.model.view(source_ref.as_deref().unwrap_or(b));
        let pairs: Vec<(String, String, String)> = from
            .into_iter()
            .filter_map(|(p, v)| {
                let to = if recursive {
                    format!("{dst}{}", p.strip_prefix(src)?)
                } else if p == src {
                    dst.to_owned()
                } else {
                    return None;
                };
                Some((p, to, v))
            })
            .collect();
        if pairs.is_empty() {
            return self.expect(&res, &Outcome::NotFound);
        }
        self.expect(&res, &Outcome::Done(pairs.len()));
        if moving {
            for (p, ..) in &pairs {
                self.stage(b, p, None);
            }
        }
        for (_, to, v) in pairs {
            self.stage(b, &to, Some(v));
        }
    }

    fn stage(&mut self, b: &str, path: &str, v: Option<String>) {
        let b = self.model.branches.get_mut(b).unwrap();
        b.staged.insert(path.to_owned(), v);
    }

    async fn content(&self, reference: &str, path: &str) -> Option<String> {
        let b = self.repo.get(reference, path).await.unwrap()?;
        Some(String::from_utf8(b.to_vec()).unwrap())
    }

    /// `changes` as a [`Diff`]: each side is told by its checksum.
    fn as_diff(changes: Vec<Change>) -> Diff {
        let name = |checksum: &str| {
            (0..4)
                .map(|i| format!("v{i}"))
                .find(|v| blake3::hash(v.as_bytes()).to_hex().as_str() == checksum)
                .unwrap()
        };
        changes
            .into_iter()
            .map(|c| {
                let side = |e: Option<ledge_rs_core::Entry>| e.map(|e| name(&e.checksum));
                (c.path, (side(c.left), side(c.right)))
            })
            .collect()
    }

    /// Every view of every branch, and the diff of two commits.
    #[allow(clippy::too_many_lines)] // one block per view
    async fn check(&mut self) {
        let at = self.log.join("\n");
        let names: Vec<String> = self.model.branches.keys().cloned().collect();
        assert_eq!(self.repo.branches().await.unwrap(), names, "{at}");
        for b in &names {
            let m = &self.model.branches[b];
            assert_eq!(self.repo.resolve(b).await.unwrap(), m.head, "{at}");
            let view = self.model.view(b);
            let listed: Vec<String> = self
                .repo
                .list(b, "")
                .await
                .unwrap()
                .into_iter()
                .map(|(p, _)| p)
                .collect();
            assert_eq!(
                listed,
                view.keys().cloned().collect::<Vec<_>>(),
                "{b}\n{at}"
            );
            let uncommitted = Self::as_diff(self.repo.uncommitted(b).await.unwrap());
            assert_eq!(
                uncommitted,
                diff(self.model.tree(m.head), &view),
                "{b}\n{at}"
            );
        }
        let b = self.branch();
        let view = self.model.view(&b);
        for p in PATHS {
            assert_eq!(
                self.content(&b, p).await.as_ref(),
                view.get(p),
                "{b}:{p}\n{at}"
            );
        }
        // Directory pages of every size, put together, on the branch and on
        // its head commit.
        let (dir, limit) = (
            self.pick(&["", "a/", "a/b/", "c/"]),
            self.pick(&[1, 2, 3, 50]),
        );
        let prefix = self.pick(&["", "a", "a/b/", "c", "x"]);
        let start = self.pick(&[None, Some("a/b/y"), Some("b"), Some("zz")]);
        let head = self.model.branches[&b].head;
        for (reference, tree) in [
            (b.clone(), &view),
            (head.to_string(), self.model.tree(head)),
        ] {
            let want: BTreeSet<String> = tree
                .keys()
                .filter_map(|p| {
                    let rest = p.strip_prefix(dir)?;
                    Some(match rest.find('/') {
                        Some(i) => p[..=dir.len() + i].to_owned(),
                        None => p.clone(),
                    })
                })
                .collect();
            let mut got = Vec::new();
            let mut after: Option<String> = None;
            loop {
                let page = self
                    .repo
                    .list_dir(&reference, dir, after.as_deref(), limit)
                    .await
                    .unwrap();
                let mut names: Vec<String> = page.entries.into_iter().map(|(p, _)| p).collect();
                names.extend(page.prefixes);
                assert!(names.len() <= limit, "{at}");
                names.sort();
                got.extend(names);
                match page.next {
                    Some(n) => after = Some(n),
                    None => break,
                }
            }
            assert_eq!(
                got,
                want.into_iter().collect::<Vec<_>>(),
                "ls {reference} {dir:?} by {limit}\n{at}"
            );

            // The recursive listing by pages (design 0023), also of prefixes
            // that aren't directories, from the start or from any key.
            let mut want: Vec<&String> = tree.keys().filter(|p| p.starts_with(prefix)).collect();
            want.retain(|p| start.is_none_or(|s| p.as_str() > s));
            let (mut got, mut after) = (Vec::new(), start.map(str::to_owned));
            loop {
                let page = self
                    .repo
                    .list_page(&reference, prefix, after.as_deref(), limit)
                    .await
                    .unwrap();
                assert!(page.items.len() <= limit, "{at}");
                got.extend(page.items.into_iter().map(|(p, _)| p));
                match page.next {
                    Some(n) => after = Some(n),
                    None => break,
                }
            }
            assert_eq!(
                got.iter().collect::<Vec<_>>(),
                want,
                "ls -r {reference} {prefix:?} after {start:?} by {limit}\n{at}"
            );
        }
        let (l, r) = (self.commit(), self.commit());
        let got = self.repo.diff(&l.to_string(), &r.to_string()).await;
        assert_eq!(
            Self::as_diff(got.unwrap()),
            diff(self.model.tree(l), self.model.tree(r)),
            "diff {l} {r}\n{at}"
        );
        let (mut got, mut after) = (Vec::new(), None::<String>);
        loop {
            let page = self
                .repo
                .diff_page(&l.to_string(), &r.to_string(), after.as_deref(), limit)
                .await
                .unwrap();
            assert!(page.items.len() <= limit, "{at}");
            got.extend(page.items);
            match page.next {
                Some(n) => after = Some(n),
                None => break,
            }
        }
        assert_eq!(
            Self::as_diff(got),
            diff(self.model.tree(l), self.model.tree(r)),
            "diff {l} {r} by {limit}\n{at}"
        );
    }
}

/// The seeds to run: `default` of them from 0, or as the environment says.
pub(crate) fn seeds(default: u64) -> std::ops::Range<u64> {
    let var = |k: &str, or: u64| std::env::var(k).map_or(or, |s| s.parse().unwrap());
    let from = var("MODEL_SEED", 0);
    from..from + var("MODEL_SEEDS", default)
}

/// Drive `repo` (new and empty, `main` unprotected) and the
/// model through `steps` random operations.
pub(crate) async fn run(repo: Arc<dyn Repo>, seed: u64, steps: usize) {
    let mut pair = Pair::new(repo, seed).await;
    pair.log.push(format!("seed {seed}"));
    for n in 0..steps {
        pair.step(n).await;
        pair.check().await;
    }
}
