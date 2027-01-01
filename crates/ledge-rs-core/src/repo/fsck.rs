//! Integrity checking (design note 0007): everything reachable from the refs
//! is re-read from storage, bypassing caches, and checked against its id,
//! its structure and the data it references.

use std::collections::{HashMap, HashSet};

use futures::{StreamExt, TryStreamExt};
use serde::de::DeserializeOwned;

use super::compact::{COMPACT_INDEX_VERSION, CompactIndex, decode_segment};
use super::{
    Repository, commit_key, staging_compact_index_key, staging_compact_run_prefix, staging_key,
    staging_prefix, validate_entry,
};
use crate::entry::Entry;
use crate::error::Result;
use crate::id::{CommitId, TreeId};
use crate::model::{BranchState, Commit, StagedRecord, TagState};
use crate::tree::{Node, node_key};

const BRANCHES: &str = "_ledge/refs/branches";
const TAGS: &str = "_ledge/refs/tags";
const CONCURRENCY: usize = 32;
/// Runs before problems found while refs keep moving are reported anyway.
const MAX_RUNS: usize = 5;

/// How much of the data to re-hash.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum DataCheck {
    /// Check that data objects exist and have the right size (one LIST).
    #[default]
    None,
    /// Also re-hash every data object (reads all the data).
    All,
    /// Also re-hash a random fraction of the data objects (`0.0..=1.0`).
    Sample(f64),
}

/// Options for [`Repository::fsck`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FsckOptions {
    /// Content verification of data objects.
    pub verify_data: DataCheck,
}

/// What kind of damage a [`FsckProblem`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProblemKind {
    /// A branch or tag that doesn't decode.
    RefCorrupt,
    /// A branch or tag that points at a missing commit.
    RefDangling,
    /// A parent commit that is missing.
    CommitMissing,
    /// A commit whose bytes don't match its id, or don't decode.
    CommitCorrupt,
    /// A commit that decodes but is inconsistent (generation).
    CommitInvalid,
    /// A tree node that is missing.
    NodeMissing,
    /// A tree node whose bytes don't match its id, or don't decode.
    NodeCorrupt,
    /// A tree node that decodes but is inconsistent (order, counts, levels,
    /// addresses outside `data/`).
    NodeInvalid,
    /// An uncommitted record that doesn't decode, or is misplaced or invalid.
    StagedCorrupt,
    /// A compacted staging index or segment that is missing, corrupt, out of
    /// order, or disagrees with the raw staging records (design 0026).
    StagingCompactionMismatch,
    /// Referenced data that is missing.
    DataMissing,
    /// Referenced data whose size differs from the entry's.
    DataSize,
    /// Referenced data whose BLAKE3 checksum differs from the entry's.
    DataChecksum,
}

impl ProblemKind {
    /// Stable name, e.g. `data-missing`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RefCorrupt => "ref-corrupt",
            Self::RefDangling => "ref-dangling",
            Self::CommitMissing => "commit-missing",
            Self::CommitCorrupt => "commit-corrupt",
            Self::CommitInvalid => "commit-invalid",
            Self::NodeMissing => "node-missing",
            Self::NodeCorrupt => "node-corrupt",
            Self::NodeInvalid => "node-invalid",
            Self::StagedCorrupt => "staged-corrupt",
            Self::StagingCompactionMismatch => "staging-compaction-mismatch",
            Self::DataMissing => "data-missing",
            Self::DataSize => "data-size",
            Self::DataChecksum => "data-checksum",
        }
    }

    /// The kind named by [`ProblemKind::as_str`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        ALL_KINDS.iter().copied().find(|k| k.as_str() == s)
    }
}

const ALL_KINDS: [ProblemKind; 13] = [
    ProblemKind::RefCorrupt,
    ProblemKind::RefDangling,
    ProblemKind::CommitMissing,
    ProblemKind::CommitCorrupt,
    ProblemKind::CommitInvalid,
    ProblemKind::NodeMissing,
    ProblemKind::NodeCorrupt,
    ProblemKind::NodeInvalid,
    ProblemKind::StagedCorrupt,
    ProblemKind::StagingCompactionMismatch,
    ProblemKind::DataMissing,
    ProblemKind::DataSize,
    ProblemKind::DataChecksum,
];

/// One finding.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FsckProblem {
    /// What is wrong.
    pub kind: ProblemKind,
    /// The storage key of the damaged (or missing) object.
    pub key: String,
    /// Details, including what referenced the object.
    pub detail: String,
}

/// The result of [`Repository::fsck`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FsckReport {
    /// Branches and tags read.
    pub refs: usize,
    /// Reachable commits checked.
    pub commits: usize,
    /// Distinct tree nodes checked.
    pub nodes: usize,
    /// Uncommitted records checked.
    pub staged_records: usize,
    /// Distinct data objects referenced (checked for presence and size).
    pub data_objects: usize,
    /// Data objects re-hashed.
    pub data_verified: usize,
    /// Everything found, sorted by kind and key.
    pub problems: Vec<FsckProblem>,
    /// Refs moved during a run that found problems, so it was repeated on
    /// the new refs (this report is the last repeat).
    pub rescanned: bool,
}

impl FsckReport {
    /// `true` if nothing is wrong.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Where a referenced data object was referenced from, and what it should be.
struct DataRef {
    size: u64,
    checksum: String,
    from: String,
}

/// What a checked node says about itself, for its parent's claims.
struct Summary {
    last_key: Option<String>,
    count: u64,
    level: u8,
}

fn short(s: &str) -> &str {
    &s[..s.len().min(12)]
}

impl Repository {
    /// Check the repository's integrity (design note 0007). Read-only.
    ///
    /// Objects that refs referenced when the run started may be deleted
    /// legitimately while it runs (a branch deleted, then GC). So a run that
    /// finds problems while the refs move is repeated on the new refs, up to
    /// `MAX_RUNS` (5) times; only problems found with stable refs are certain.
    pub async fn fsck(&self, opts: &FsckOptions) -> Result<FsckReport> {
        let mut rescanned = false;
        for _ in 1..MAX_RUNS {
            let (mut report, before) = self.fsck_once(opts).await?;
            if report.is_clean() || self.fsck_refs_snapshot().await? == before {
                report.rescanned = rescanned;
                return Ok(report);
            }
            rescanned = true;
        }
        let (mut report, _) = self.fsck_once(opts).await?;
        report.rescanned = true;
        Ok(report)
    }

    /// Raw ref keys and bytes, to notice refs moving during a run.
    async fn fsck_refs_snapshot(&self) -> Result<Vec<(String, Vec<u8>)>> {
        let store = &self.inner.store;
        let mut out = Vec::new();
        for prefix in [BRANCHES, TAGS] {
            for key in store.list(prefix).await? {
                if let Some((b, _)) = store.get(&key).await? {
                    out.push((key, b.to_vec()));
                }
            }
        }
        out.sort();
        Ok(out)
    }

    async fn fsck_once(&self, opts: &FsckOptions) -> Result<(FsckReport, Vec<(String, Vec<u8>)>)> {
        let snapshot = self.fsck_refs_snapshot().await?;
        let mut scan = Scan::default();
        scan.report.refs = snapshot.len();
        let (roots, tokens, compacted) = scan.refs(&snapshot);
        let trees = self.fsck_commits(&mut scan, roots).await?;
        self.fsck_trees(&mut scan, trees).await?;
        self.fsck_staged(&mut scan, tokens).await?;
        self.fsck_compacted(&mut scan, compacted).await?;
        // Data last: everything referenced above was written before it.
        self.fsck_data(&mut scan, opts.verify_data).await?;
        let Scan {
            mut report,
            mut problems,
            ..
        } = scan;
        problems.sort();
        report.problems = problems;
        Ok((report, snapshot))
    }

    /// Commits reachable from `roots` (commit, ref key); returns their trees.
    async fn fsck_commits(
        &self,
        scan: &mut Scan,
        roots: Vec<(CommitId, String)>,
    ) -> Result<Vec<(TreeId, String)>> {
        let store = &self.inner.store;
        let mut commits: HashMap<CommitId, Option<Commit>> = HashMap::new();
        let mut trees = Vec::new();
        let mut stack: Vec<(CommitId, String, bool)> =
            roots.into_iter().map(|(c, r)| (c, r, true)).collect();
        while let Some((id, from, from_ref)) = stack.pop() {
            if commits.contains_key(&id) {
                continue;
            }
            let key = commit_key(&id);
            let commit = match store.get(&key).await? {
                None if from_ref => {
                    scan.problem(
                        ProblemKind::RefDangling,
                        from,
                        format!("commit {id} is missing"),
                    );
                    None
                }
                None => {
                    scan.problem(ProblemKind::CommitMissing, key, format!("parent of {from}"));
                    None
                }
                Some((b, _)) if CommitId::of(&b) != id => {
                    scan.problem(
                        ProblemKind::CommitCorrupt,
                        key,
                        "content hash mismatch".into(),
                    );
                    None
                }
                Some((b, _)) => match decode::<Commit>(&b) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        scan.problem(ProblemKind::CommitCorrupt, key, e);
                        None
                    }
                },
            };
            if let Some(c) = &commit {
                let here = format!("commit {}", short(&id.to_string()));
                trees.push((c.tree, here.clone()));
                stack.extend(c.parents.iter().map(|p| (*p, here.clone(), false)));
            }
            commits.insert(id, commit);
        }
        scan.report.commits = commits.len();
        for (id, c) in &commits {
            let Some(c) = c else { continue };
            let parents: Option<Vec<u64>> = c
                .parents
                .iter()
                .map(|p| {
                    commits
                        .get(p)
                        .and_then(|pc| pc.as_ref().map(|pc| pc.generation))
                })
                .collect();
            if let Some(gens) = parents {
                let want = 1 + gens.into_iter().max().unwrap_or(0);
                if c.generation != want {
                    scan.problem(
                        ProblemKind::CommitInvalid,
                        commit_key(id),
                        format!("generation {} (expected {want})", c.generation),
                    );
                }
            }
        }
        Ok(trees)
    }

    /// Every node of every tree, each once, level by level.
    async fn fsck_trees(&self, scan: &mut Scan, trees: Vec<(TreeId, String)>) -> Result<()> {
        let trees_api = &self.inner.trees;
        let mut nodes: HashMap<TreeId, Option<Summary>> = HashMap::new();
        let mut edges: Vec<Edge> = Vec::new();
        let mut frontier = trees;
        while !frontier.is_empty() {
            let mut batch = Vec::new();
            for (id, from) in std::mem::take(&mut frontier) {
                if nodes.insert(id, None).is_none() {
                    batch.push((id, from));
                }
            }
            let loaded: Vec<_> = futures::stream::iter(batch)
                .map(|(id, from)| async move {
                    Ok::<_, crate::Error>((id, from, trees_api.load_uncached(id).await?))
                })
                .buffer_unordered(CONCURRENCY)
                .try_collect()
                .await?;
            for (id, from, node) in loaded {
                let key = node_key(&id);
                match node {
                    None => scan.problem(
                        ProblemKind::NodeMissing,
                        key,
                        format!("referenced by {from}"),
                    ),
                    Some(Err(e)) => scan.problem(
                        ProblemKind::NodeCorrupt,
                        key,
                        format!("{e} (referenced by {from})"),
                    ),
                    Some(Ok(n)) => {
                        let summary = scan.node(id, &n, &mut edges, &mut frontier);
                        nodes.insert(id, Some(summary));
                    }
                }
            }
        }
        scan.report.nodes = nodes.len();
        for e in edges {
            let Some(Some(s)) = nodes.get(&e.child) else {
                continue; // already reported as missing or corrupt
            };
            if s.last_key.as_deref() != Some(e.last_key.as_str())
                || s.count != e.count
                || s.level != e.level
            {
                scan.problem(
                    ProblemKind::NodeInvalid,
                    node_key(&e.parent),
                    format!(
                        "child {} is described as (last key {:?}, {} entries, level {}) but has ({:?}, {}, {})",
                        short(&e.child.to_string()),
                        e.last_key,
                        e.count,
                        e.level,
                        s.last_key,
                        s.count,
                        s.level
                    ),
                );
            }
        }
        Ok(())
    }

    /// Uncommitted records of every live staging token (token, branch key).
    async fn fsck_staged(&self, scan: &mut Scan, tokens: Vec<(String, String)>) -> Result<()> {
        let store = &self.inner.store;
        let mut seen = HashSet::new();
        for (token, branch) in tokens {
            if !seen.insert(token.clone()) {
                continue;
            }
            for key in store.list(&staging_prefix(&token)).await? {
                let Some((b, _)) = store.get(&key).await? else {
                    continue; // removed by a concurrent reset or GC
                };
                scan.report.staged_records += 1;
                let rec = match decode::<StagedRecord>(&b) {
                    Ok(r) => r,
                    Err(e) => {
                        scan.problem(ProblemKind::StagedCorrupt, key, e);
                        continue;
                    }
                };
                if staging_key(&token, &rec.path) != key {
                    scan.problem(
                        ProblemKind::StagedCorrupt,
                        key,
                        format!("record for {} is stored under the wrong key", rec.path),
                    );
                    continue;
                }
                if let Some(e) = rec.entry {
                    if let Err(err) = validate_entry(&e) {
                        scan.problem(
                            ProblemKind::StagedCorrupt,
                            key,
                            format!("{}: {err}", rec.path),
                        );
                        continue;
                    }
                    let from = format!("uncommitted {} on {branch}", rec.path);
                    scan.reference(&e, from);
                }
            }
        }
        Ok(())
    }

    /// Check each referenced compaction index and its segments, bypassing caches,
    /// and sample a few lines per segment against the raw staging records (design 0026).
    async fn fsck_compacted(
        &self,
        scan: &mut Scan,
        compacted: Vec<(String, String, String)>,
    ) -> Result<()> {
        let store = &self.inner.store;
        let mut seen = HashSet::new();
        for (token, run_id, branch) in compacted {
            if !seen.insert((token.clone(), run_id.clone())) {
                continue;
            }
            let index_key = staging_compact_index_key(&token, &run_id);
            let Some((bytes, _)) = store.get(&index_key).await? else {
                scan.problem(
                    ProblemKind::StagingCompactionMismatch,
                    index_key,
                    format!("missing compaction index for {token} on {branch}"),
                );
                continue;
            };
            let index = match decode::<CompactIndex>(&bytes) {
                Ok(idx) => idx,
                Err(e) => {
                    scan.problem(ProblemKind::StagingCompactionMismatch, index_key, e);
                    continue;
                }
            };
            if index.v != COMPACT_INDEX_VERSION {
                scan.problem(
                    ProblemKind::StagingCompactionMismatch,
                    index_key,
                    format!("unsupported compaction index version {}", index.v),
                );
                continue;
            }
            let counted: Option<usize> = index
                .segments
                .iter()
                .try_fold(0usize, |acc, s| acc.checked_add(s.count));
            if counted != Some(index.records) {
                scan.problem(
                    ProblemKind::StagingCompactionMismatch,
                    index_key.clone(),
                    format!(
                        "segment counts sum to {:?}, index says {}",
                        counted, index.records
                    ),
                );
            }
            let run_prefix = staging_compact_run_prefix(&token, &run_id);
            let mut prev_last: Option<&str> = None;
            for seg in &index.segments {
                if let Some(prev) = prev_last
                    && seg.first.as_str() <= prev
                {
                    scan.problem(
                        ProblemKind::StagingCompactionMismatch,
                        seg.key.clone(),
                        format!("segment overlaps or is out of order after {prev:?}"),
                    );
                }
                prev_last = Some(&seg.last);
                self.fsck_compacted_segment(scan, &token, &branch, &run_prefix, seg)
                    .await?;
            }
        }
        Ok(())
    }

    /// Verify one compacted segment's key, digest, ordering, bounds, and a
    /// deterministic sample of lines against the raw staging records.
    async fn fsck_compacted_segment(
        &self,
        scan: &mut Scan,
        token: &str,
        branch: &str,
        run_prefix: &str,
        seg: &super::compact::CompactSegmentRef,
    ) -> Result<()> {
        let store = &self.inner.store;
        if !seg.key.starts_with(run_prefix) {
            scan.problem(
                ProblemKind::StagingCompactionMismatch,
                seg.key.clone(),
                format!("segment key outside {run_prefix}"),
            );
            return Ok(());
        }
        let Some((seg_bytes, _)) = store.get(&seg.key).await? else {
            scan.problem(
                ProblemKind::StagingCompactionMismatch,
                seg.key.clone(),
                format!("missing compaction segment for {token} on {branch}"),
            );
            return Ok(());
        };
        let got_hash = blake3::hash(&seg_bytes).to_hex().to_string();
        if got_hash != seg.blake3 {
            scan.problem(
                ProblemKind::StagingCompactionMismatch,
                seg.key.clone(),
                format!(
                    "BLAKE3 {} expected {}",
                    short(&got_hash),
                    short(&seg.blake3)
                ),
            );
            return Ok(());
        }
        let lines = match decode_segment(&seg_bytes, &seg.key) {
            Ok(l) => l,
            Err(e) => {
                scan.problem(
                    ProblemKind::StagingCompactionMismatch,
                    seg.key.clone(),
                    e.to_string(),
                );
                return Ok(());
            }
        };
        if lines.is_empty() || lines.len() != seg.count {
            scan.problem(
                ProblemKind::StagingCompactionMismatch,
                seg.key.clone(),
                format!("{} records in segment, expected {}", lines.len(), seg.count),
            );
            return Ok(());
        }
        if lines[0].0 != seg.first || lines[lines.len() - 1].0 != seg.last {
            scan.problem(
                ProblemKind::StagingCompactionMismatch,
                seg.key.clone(),
                format!(
                    "bounds {:?}..={:?} do not match index {:?}..={:?}",
                    lines[0].0,
                    lines[lines.len() - 1].0,
                    seg.first,
                    seg.last
                ),
            );
        }
        for idx in sample_indices(lines.len(), 8) {
            let (path, seg_entry) = &lines[idx];
            let raw_key = staging_key(token, path);
            match store.get(&raw_key).await? {
                None => scan.problem(
                    ProblemKind::StagingCompactionMismatch,
                    seg.key.clone(),
                    format!("raw record missing for {path} ({raw_key})"),
                ),
                Some((raw_bytes, _)) => match decode::<StagedRecord>(&raw_bytes) {
                    Ok(raw) if raw.path == *path && raw.entry == *seg_entry => {}
                    Ok(_) => scan.problem(
                        ProblemKind::StagingCompactionMismatch,
                        seg.key.clone(),
                        format!("raw record disagrees with compacted entry for {path}"),
                    ),
                    Err(e) => {
                        scan.problem(ProblemKind::StagingCompactionMismatch, raw_key, e);
                    }
                },
            }
        }
        Ok(())
    }

    /// Referenced data: present with the right size; optionally re-hashed.
    async fn fsck_data(&self, scan: &mut Scan, verify: DataCheck) -> Result<()> {
        let store = &self.inner.store;
        scan.report.data_objects = scan.data.len();
        let listed: HashMap<String, u64> = store
            .list_meta("data")
            .await?
            .into_iter()
            .map(|(k, size, _)| (k, size))
            .collect();
        let mut present: Vec<(String, String, String)> = Vec::new();
        let mut found = Vec::new();
        for (address, r) in &scan.data {
            match listed.get(address) {
                None => found.push((
                    ProblemKind::DataMissing,
                    address.clone(),
                    format!("referenced by {}", r.from),
                )),
                Some(&size) if size != r.size => found.push((
                    ProblemKind::DataSize,
                    address.clone(),
                    format!("{size} bytes, expected {} ({})", r.size, r.from),
                )),
                Some(_) => present.push((address.clone(), r.checksum.clone(), r.from.clone())),
            }
        }
        for (kind, key, detail) in found {
            scan.problem(kind, key, detail);
        }
        let selected: Vec<(String, String, String)> = match verify {
            DataCheck::None => Vec::new(),
            DataCheck::All => present,
            DataCheck::Sample(rate) => {
                let salt = ulid::Ulid::generate().to_string();
                present
                    .into_iter()
                    .filter(|(a, _, _)| sampled(&salt, a, rate))
                    .collect()
            }
        };
        scan.report.data_verified = selected.len();
        let mismatches: Vec<Option<FsckProblem>> = futures::stream::iter(selected)
            .map(|(address, checksum, from)| async move {
                let Some((_, mut stream)) = store.get_stream(&address).await? else {
                    return Ok::<_, crate::Error>(Some(FsckProblem {
                        kind: ProblemKind::DataMissing,
                        key: address,
                        detail: format!("referenced by {from}"),
                    }));
                };
                let mut hasher = blake3::Hasher::new();
                while let Some(chunk) = stream.next().await {
                    hasher.update(&chunk?);
                }
                let got = hasher.finalize().to_hex().to_string();
                Ok((got != checksum).then(|| FsckProblem {
                    kind: ProblemKind::DataChecksum,
                    key: address,
                    detail: format!(
                        "BLAKE3 {} expected {} ({from})",
                        short(&got),
                        short(&checksum)
                    ),
                }))
            })
            .buffer_unordered(CONCURRENCY / 2)
            .try_collect()
            .await?;
        scan.problems.extend(mismatches.into_iter().flatten());
        Ok(())
    }
}

/// Whether `address` is in this run's random sample (`salt` changes per run).
fn sampled(salt: &str, address: &str, rate: f64) -> bool {
    let h = blake3::hash(format!("{salt}{address}").as_bytes());
    let x = u64::from_le_bytes(h.as_bytes()[..8].try_into().expect("8 bytes"));
    #[allow(clippy::cast_precision_loss)] // a sampling threshold
    let unit = x as f64 / u64::MAX as f64;
    unit < rate
}

/// A commit a ref points at, with the ref's key.
type Root = (CommitId, String);
/// A staging token a branch references, with the branch's key.
type LiveToken = (String, String);
/// A compacted staging token `(token, run_id, branch_key)`.
type CompactedToken = (String, String, String);

/// Up to `max` deterministic indices spanning `0..len` (always including the ends).
fn sample_indices(len: usize, max: usize) -> Vec<usize> {
    if len <= max {
        return (0..len).collect();
    }
    let mut out = Vec::with_capacity(max);
    for i in 0..max {
        out.push(i * (len - 1) / (max - 1));
    }
    out.dedup();
    out
}

/// A parent's claim about one child node.
struct Edge {
    parent: TreeId,
    child: TreeId,
    last_key: String,
    count: u64,
    level: u8,
}

/// What one fsck run has found so far.
#[derive(Default)]
struct Scan {
    report: FsckReport,
    problems: Vec<FsckProblem>,
    /// Referenced data: address -> what it should be, and who referenced it.
    data: HashMap<String, DataRef>,
}

impl Scan {
    fn problem(&mut self, kind: ProblemKind, key: String, detail: String) {
        self.problems.push(FsckProblem { kind, key, detail });
    }

    fn reference(&mut self, e: &Entry, from: String) {
        self.data
            .entry(e.address.clone())
            .or_insert_with(|| DataRef {
                size: e.size,
                checksum: e.checksum.clone(),
                from,
            });
    }

    /// Decode the refs; returns root commits, live staging tokens, and
    /// compacted staging tokens, each with the ref key they came from.
    fn refs(
        &mut self,
        snapshot: &[(String, Vec<u8>)],
    ) -> (Vec<Root>, Vec<LiveToken>, Vec<CompactedToken>) {
        let mut roots = Vec::new();
        let mut tokens = Vec::new();
        let mut compacted = Vec::new();
        for (key, bytes) in snapshot {
            if key.starts_with(BRANCHES) {
                match decode::<BranchState>(bytes) {
                    Ok(s) => {
                        roots.push((s.commit, key.clone()));
                        tokens.extend(s.tokens().into_iter().map(|t| (t, key.clone())));
                        for (tok, run_id) in &s.compacted {
                            if !s.sealed.contains(tok) {
                                self.problem(
                                    ProblemKind::StagingCompactionMismatch,
                                    key.clone(),
                                    format!("compacted token {tok} is not in sealed"),
                                );
                            }
                            compacted.push((tok.clone(), run_id.clone(), key.clone()));
                        }
                    }
                    Err(e) => self.problem(ProblemKind::RefCorrupt, key.clone(), e),
                }
            } else {
                match decode::<TagState>(bytes) {
                    Ok(t) => roots.push((t.commit, key.clone())),
                    Err(e) => self.problem(ProblemKind::RefCorrupt, key.clone(), e),
                }
            }
        }
        (roots, tokens, compacted)
    }

    /// Check one decoded node; queue its children and their claims.
    fn node(
        &mut self,
        id: TreeId,
        node: &Node,
        edges: &mut Vec<Edge>,
        frontier: &mut Vec<(TreeId, String)>,
    ) -> Summary {
        let key = node_key(&id);
        let here = format!("node {}", short(&id.to_string()));
        match node {
            Node::Leaf(entries) => {
                if !entries.windows(2).all(|w| w[0].0 < w[1].0) {
                    self.problem(
                        ProblemKind::NodeInvalid,
                        key.clone(),
                        "entries out of order".into(),
                    );
                }
                for (path, e) in entries {
                    if let Err(err) = validate_entry(e) {
                        self.problem(
                            ProblemKind::NodeInvalid,
                            key.clone(),
                            format!("{path}: {err}"),
                        );
                    } else {
                        self.reference(e, format!("{path} in {here}"));
                    }
                }
                Summary {
                    last_key: entries.last().map(|(k, _)| k.clone()),
                    count: entries.len() as u64,
                    level: 0,
                }
            }
            Node::Inner { level, children } => {
                if *level == 0 || !children.windows(2).all(|w| w[0].last_key < w[1].last_key) {
                    self.problem(
                        ProblemKind::NodeInvalid,
                        key,
                        "children out of order".into(),
                    );
                }
                for c in children {
                    edges.push(Edge {
                        parent: id,
                        child: c.id,
                        last_key: c.last_key.clone(),
                        count: c.count,
                        level: level.saturating_sub(1),
                    });
                    frontier.push((c.id, here.clone()));
                }
                Summary {
                    last_key: children.last().map(|c| c.last_key.clone()),
                    count: children.iter().map(|c| c.count).sum(),
                    level: *level,
                }
            }
        }
    }
}

fn decode<T: DeserializeOwned>(b: &[u8]) -> std::result::Result<T, String> {
    serde_json::from_slice(b).map_err(|e| format!("does not decode: {e}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use bytes::Bytes;

    use super::*;
    use crate::id::TreeId;
    use crate::model::Commit;
    use crate::tree::TreeConfig;
    use crate::{RepoOptions, Repository};

    /// A node with a valid id but a lying parent: only the structural
    /// checks can catch it.
    #[tokio::test]
    async fn structurally_invalid_node_is_reported() {
        let r = Repository::create(
            Arc::new(object_store::memory::InMemory::new()),
            "",
            "main",
            TreeConfig {
                leaf_target: 2,
                inner_target: 2,
            },
            RepoOptions::default(),
        )
        .await
        .unwrap();
        r.set_protected_branches(vec![]).await.unwrap();
        for i in 0..40 {
            r.put("main", &format!("f{i:02}"), Bytes::from(vec![1u8; i]))
                .await
                .unwrap();
        }
        let head = r.commit("main", "many", BTreeMap::new()).await.unwrap();
        assert!(r.fsck(&FsckOptions::default()).await.unwrap().is_clean());

        let c = r.commit_info(head).await.unwrap();
        let root = r.inner.trees.load(c.tree).await.unwrap();
        let Node::Inner { level, children } = &*root else {
            panic!("expected an inner root");
        };
        let mut children = children.clone();
        children[0].count += 1;
        let forged = Node::Inner {
            level: *level,
            children,
        }
        .encode();
        let forged_id = TreeId::of(&forged);
        r.inner
            .store
            .put(&node_key(&forged_id), Bytes::from(forged))
            .await
            .unwrap();
        let bad = r
            .write_commit(Commit {
                tree: forged_id,
                parents: vec![head],
                generation: c.generation + 1,
                message: "forged".into(),
                ..c
            })
            .await
            .unwrap();
        r.create_branch("forged", &bad.to_string()).await.unwrap();
        let rep = r.fsck(&FsckOptions::default()).await.unwrap();
        let kinds: Vec<_> = rep.problems.iter().map(|p| p.kind).collect();
        assert_eq!(kinds, [ProblemKind::NodeInvalid], "{rep:?}");
        assert!(rep.problems[0].detail.contains("entries"), "{rep:?}");
    }
}
