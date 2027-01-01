//! Filesystem operations: metadata-only copy, move, recursive delete, and
//! one-directory listings. See design note 0006.
//!
//! A directory is a prefix ending in `/` that some path starts with; there
//! are no empty directories.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use futures::{StreamExt, TryStreamExt};

use super::{
    Repository, Resolved, STAGING_CONCURRENCY, now_ms, parse_ref_expr, tag_key, validate_name,
    validate_path,
};
use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::tree::{Child, resume_key};

/// Options for [`Repository::copy`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopyOptions {
    /// Read the source at this ref expression instead of the target branch
    /// (e.g. `main~3`, a tag, a commit id).
    pub source_ref: Option<String>,
    /// Copy every path under `src/` to `dst/`.
    pub recursive: bool,
}

/// One page of a directory listing (see [`Repository::list_dir`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    /// Files directly in the directory: full path and entry.
    pub entries: Vec<(String, Entry)>,
    /// Sub-directories: full paths ending in `/`.
    pub prefixes: Vec<String>,
    /// Cursor for the next page (`after`), if there is one.
    pub next: Option<String>,
}

/// `dir` as a directory prefix: `""` stays the root, otherwise it ends in `/`.
fn as_dir(dir: &str) -> String {
    if dir.is_empty() || dir.ends_with('/') {
        dir.to_owned()
    } else {
        format!("{dir}/")
    }
}

/// The child of directory `prefix` that `path` (inside it) belongs to.
fn child_of(prefix: &str, path: &str) -> Option<String> {
    let rest = path.strip_prefix(prefix)?;
    Some(match rest.find('/') {
        Some(pos) => path[..=prefix.len() + pos].to_owned(),
        None => path.to_owned(),
    })
}

/// `(from, to, entry)` of one copied path.
type CopyPair = (String, String, Entry);

/// The order to stage copies in. With `onto_sources`, a copy may land on a
/// path that is itself copied (`mv a/b/ a/` puts `a/b/b/x` on `a/b/x`), and
/// must wait until that path's own copy is staged: then its content is
/// referenced throughout, and the copies of a round can be validated before
/// their sources are overwritten (#394). Usually one round.
fn copy_rounds(pairs: &[CopyPair], onto_sources: bool) -> Vec<Vec<&CopyPair>> {
    let mut waiting: Vec<&CopyPair> = pairs.iter().collect();
    let mut rounds = Vec::new();
    while onto_sources && !waiting.is_empty() {
        let sources: HashSet<&str> = waiting.iter().map(|(from, ..)| from.as_str()).collect();
        let (blocked, ready): (Vec<_>, Vec<_>) = waiting
            .iter()
            .partition(|(_, to, _)| sources.contains(to.as_str()));
        if ready.is_empty() {
            break; // a cycle; a directory is never copied into itself
        }
        rounds.push(ready);
        waiting = blocked;
    }
    if !waiting.is_empty() {
        rounds.push(waiting);
    }
    rounds
}

impl Repository {
    /// One page of the children of directory `prefix` on `reference` (a
    /// branch includes uncommitted changes): files directly in it, and its
    /// sub-directories. `prefix` is `""` or ends in `/` (added if missing).
    /// Pages are in path order; pass `next` back as `after`.
    pub async fn list_dir(
        &self,
        reference: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing> {
        let prefix = as_dir(prefix);
        let limit = limit.max(1);
        let (tree, staged) = match self.resolve_full(reference).await? {
            Resolved::Branch(state) => {
                let c = self.commit_info(state.commit).await?;
                let from = after.map(resume_key);
                let staged: BTreeMap<String, Option<Entry>> = self
                    .read_staged(&state.tokens(), &state.compacted, Some(&prefix))
                    .await?
                    .into_iter()
                    .filter(|(k, _)| k.starts_with(&prefix) && from.as_ref().is_none_or(|f| k >= f))
                    .collect();
                (c.tree, staged)
            }
            Resolved::Commit(id) => (self.commit_info(id).await?.tree, BTreeMap::new()),
        };
        let trees = &self.inner.trees;
        if staged.is_empty() {
            let (children, more) = trees.children(tree, &prefix, after, limit).await?;
            return Ok(page(children, more));
        }

        // Each staged delete removes at most one committed child, so this many
        // committed children are enough to fill the page exactly.
        let deletes = staged.values().filter(|e| e.is_none()).count();
        let (committed, more) = trees
            .children(tree, &prefix, after, limit + deletes + 1)
            .await?;
        // With more committed children to come, staged additions past the
        // last one fetched belong to a later page.
        let bound: Option<String> = if more {
            committed.last().map(|c| c.path().to_owned())
        } else {
            None
        };
        let in_bound = |p: &str| bound.as_deref().is_none_or(|b| p <= b);

        // Directories that only have staged deletes may have been emptied.
        let mut dirs_with_puts = HashSet::new();
        let mut dirs_with_deletes = HashSet::new();
        for (path, e) in &staged {
            if let Some(child) = child_of(&prefix, path).filter(|c| c.ends_with('/')) {
                if e.is_some() {
                    dirs_with_puts.insert(child);
                } else {
                    dirs_with_deletes.insert(child);
                }
            }
        }

        let mut merged: BTreeMap<String, Option<Entry>> = BTreeMap::new();
        for c in committed {
            match c {
                Child::File(p, e) => {
                    let e = match staged.get(&p) {
                        Some(staged) => staged.clone(),
                        None => Some(e),
                    };
                    if let Some(e) = e {
                        merged.insert(p, Some(e));
                    }
                }
                Child::Dir(d) => {
                    let emptied = dirs_with_deletes.contains(&d)
                        && !dirs_with_puts.contains(&d)
                        && self.dir_emptied(tree, &d, &staged).await?;
                    if !emptied {
                        merged.insert(d, None);
                    }
                }
            }
        }
        for (path, e) in &staged {
            let Some(child) = child_of(&prefix, path) else {
                continue;
            };
            if !in_bound(&child) {
                continue;
            }
            match e {
                Some(e) if child == *path => {
                    merged.insert(child, Some(e.clone()));
                }
                Some(_) => {
                    merged.entry(child).or_insert(None);
                }
                None => {}
            }
        }
        let total = merged.len();
        let children: Vec<Child> = merged
            .into_iter()
            .take(limit)
            .map(|(p, e)| match e {
                Some(e) => Child::File(p, e),
                None => Child::Dir(p),
            })
            .collect();
        Ok(page(children, total > limit || more))
    }

    /// Whether every committed path under `dir` is deleted by `staged`.
    async fn dir_emptied(
        &self,
        tree: crate::id::TreeId,
        dir: &str,
        staged: &BTreeMap<String, Option<Entry>>,
    ) -> Result<bool> {
        Ok(self
            .inner
            .trees
            .scan(tree, dir)
            .await?
            .iter()
            .all(|(p, _)| matches!(staged.get(p), Some(None))))
    }

    /// Copy `src` to `dst` on `branch` without copying bytes: the new entries
    /// point at the same data (uncommitted until [`Repository::commit`]).
    /// Returns how many paths were copied. See [`CopyOptions`].
    pub async fn copy(
        &self,
        branch: &str,
        src: &str,
        dst: &str,
        opts: &CopyOptions,
    ) -> Result<usize> {
        self.ensure_unprotected(branch).await?;
        let source_ref = opts.source_ref.as_deref().unwrap_or(branch);
        let pairs = self.copy_plan(source_ref, src, dst, opts.recursive).await?;
        self.apply_copy(branch, source_ref, src, opts.recursive, &pairs)
            .await?;
        Ok(pairs.len())
    }

    /// Move `src` to `dst` on `branch` (copy, then delete the sources).
    /// Returns how many paths moved.
    pub async fn rename(
        &self,
        branch: &str,
        src: &str,
        dst: &str,
        recursive: bool,
    ) -> Result<usize> {
        self.ensure_unprotected(branch).await?;
        let pairs = self.copy_plan(branch, src, dst, recursive).await?;
        self.apply_copy(branch, branch, src, recursive, &pairs)
            .await?;
        // Copies first: an interrupted move leaves duplicates, never a loss.
        // A source that is also a destination (`mv a/b/ a/` with `a/b/b/x`)
        // now holds moved data and must stay.
        let targets: HashSet<String> = pairs.iter().map(|(_, to, _)| to.clone()).collect();
        let deletes = pairs
            .iter()
            .filter(|(from, _, _)| !targets.contains(from))
            .map(|(from, _, _)| (from.clone(), None))
            .collect();
        self.stage_all(branch, deletes).await?;
        Ok(pairs.len())
    }

    /// Stage the copies of a plan, with the GC safety checks of design 0006.
    async fn apply_copy(
        &self,
        branch: &str,
        source_ref: &str,
        src: &str,
        recursive: bool,
        pairs: &[(String, String, Entry)],
    ) -> Result<()> {
        self.branch(branch).await?;
        if !self.is_named_ref(source_ref).await? {
            // A bare commit id may be unreachable, and its data collected.
            self.ensure_data_exists(pairs).await?;
        }
        let now = now_ms();
        for round in copy_rounds(pairs, source_ref == branch) {
            let copies = round
                .iter()
                .map(|(_, to, e)| {
                    let mut e = e.clone();
                    e.mtime_ms = now;
                    (to.clone(), Some(e))
                })
                .collect();
            self.stage_all(branch, copies).await?;
            // Before the next round overwrites any of these sources.
            self.validate_sources(source_ref, src, recursive, &round)
                .await?;
        }
        Ok(())
    }

    /// Delete every path under directory `prefix` on `branch`, including
    /// uncommitted ones (uncommitted until [`Repository::commit`]). Returns
    /// how many; 0 if there were none. The root (`""`) is refused.
    pub async fn delete_prefix(&self, branch: &str, prefix: &str) -> Result<usize> {
        if prefix.is_empty() || prefix == "/" {
            return Err(Error::invalid(
                "prefix (refusing to delete the whole branch)",
                prefix,
            ));
        }
        validate_path(prefix)?;
        let prefix = as_dir(prefix);
        self.ensure_unprotected(branch).await?;
        let paths: Vec<String> = self
            .list(branch, &prefix)
            .await?
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        let n = paths.len();
        self.stage_all(branch, paths.into_iter().map(|p| (p, None)).collect())
            .await?;
        Ok(n)
    }

    /// `(from, to, entry)` for a copy or move, after checking the paths.
    async fn copy_plan(
        &self,
        source_ref: &str,
        src: &str,
        dst: &str,
        recursive: bool,
    ) -> Result<Vec<(String, String, Entry)>> {
        if !recursive {
            validate_path(src)?;
            validate_path(dst)?;
            if src.ends_with('/') || dst.ends_with('/') {
                return Err(Error::invalid(
                    "path (a directory; copy it with recursive)",
                    if src.ends_with('/') { src } else { dst },
                ));
            }
            if src == dst {
                return Err(Error::invalid("destination (same as the source)", dst));
            }
            let Some(entry) = self.stat(source_ref, src).await? else {
                let hint = if self.list(source_ref, &as_dir(src)).await?.is_empty() {
                    ""
                } else {
                    " (a directory; use recursive)"
                };
                return Err(Error::NotFound(format!("{source_ref}:{src}{hint}")));
            };
            return Ok(vec![(src.to_owned(), dst.to_owned(), entry)]);
        }
        validate_path(src)?;
        validate_path(dst)?;
        let (from, to) = (as_dir(src), as_dir(dst));
        if from == to {
            return Err(Error::invalid("destination (same as the source)", dst));
        }
        if to.starts_with(&from) {
            return Err(Error::invalid(
                "destination (inside the source directory)",
                dst,
            ));
        }
        let entries = self.list(source_ref, &from).await?;
        if entries.is_empty() {
            return Err(Error::NotFound(format!("{source_ref}:{from}")));
        }
        Ok(entries
            .into_iter()
            .map(|(p, e)| {
                let rest = &p[from.len()..];
                (p.clone(), format!("{to}{rest}"), e)
            })
            .collect())
    }

    /// Stage many changes concurrently (each is the usual staging protocol).
    async fn stage_all(&self, branch: &str, changes: Vec<(String, Option<Entry>)>) -> Result<()> {
        futures::stream::iter(changes)
            .map(|(p, e)| async move { self.stage(branch, &p, e).await })
            .buffer_unordered(STAGING_CONCURRENCY)
            .try_collect::<Vec<()>>()
            .await?;
        Ok(())
    }

    /// Whether the base of a ref expression is a branch or a tag (so its
    /// commits are reachable and their data protected from GC).
    async fn is_named_ref(&self, reference: &str) -> Result<bool> {
        let (base, _) = parse_ref_expr(reference)?;
        if validate_name("ref", base).is_err() {
            return Ok(false);
        }
        Ok(self.read_branch(base).await?.is_some()
            || self.inner.store.get(&tag_key(base)).await?.is_some())
    }

    async fn ensure_data_exists(&self, pairs: &[(String, String, Entry)]) -> Result<()> {
        let addresses: Vec<String> = pairs
            .iter()
            .map(|(_, _, e)| e.address.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let found: Vec<(String, bool)> = futures::stream::iter(addresses)
            .map(|a| async move {
                let ok = self.inner.store.exists(&a).await?;
                Ok::<_, Error>((a, ok))
            })
            .buffer_unordered(STAGING_CONCURRENCY)
            .try_collect()
            .await?;
        if let Some((a, _)) = found.iter().find(|(_, ok)| !ok) {
            return Err(Error::NotFound(format!(
                "data at {a} (garbage-collected: the source commit is no longer reachable)"
            )));
        }
        Ok(())
    }

    /// Validate after write (design 0006, "Garbage collection"): the source
    /// must still reference every copied address now that the copies are
    /// staged.
    async fn validate_sources(
        &self,
        source_ref: &str,
        src: &str,
        recursive: bool,
        pairs: &[&CopyPair],
    ) -> Result<()> {
        let now: HashSet<String> = if recursive {
            self.list(source_ref, &as_dir(src))
                .await?
                .into_iter()
                .map(|(_, e)| e.address)
                .collect()
        } else {
            self.stat(source_ref, src)
                .await?
                .map(|e| e.address)
                .into_iter()
                .collect()
        };
        let gone: Vec<&str> = pairs
            .iter()
            .filter(|(_, _, e)| !now.contains(&e.address))
            .map(|(_, to, _)| to.as_str())
            .collect();
        if gone.is_empty() {
            return Ok(());
        }
        Err(Error::ConcurrentUpdate(format!(
            "{source_ref}:{src} changed during the copy; reset and retry: {}",
            gone.join(", ")
        )))
    }
}

fn page(children: Vec<Child>, more: bool) -> Listing {
    let next = more
        .then(|| children.last().map(|c| c.path().to_owned()))
        .flatten();
    let mut out = Listing {
        next,
        ..Listing::default()
    };
    for c in children {
        match c {
            Child::File(p, e) => out.entries.push((p, e)),
            Child::Dir(d) => out.prefixes.push(d),
        }
    }
    out
}
