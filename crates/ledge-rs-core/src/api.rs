//! One interface, two backends: [`Repo`] is implemented by the embedded
//! [`Repository`] (talks to the bucket) and by `ledge_rs_client::RemoteRepository`
//! (talks to `ledge-server`). Integrations should be written against
//! `Arc<dyn Repo>` so they work with either.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};

use crate::entry::Entry;
use crate::error::{Error, Result};
use crate::id::CommitId;
use crate::model::Commit;
use crate::repo::{
    AheadBehind, CopyOptions, FsckOptions, FsckReport, GcOptions, GcReport, Listing, MergeOptions,
    ObjectOptions, Page, Repository, ResetScope, SignatureReport, Tombstone,
};
use crate::tree::Change;

/// Object bytes as a stream (constant memory for any object size).
pub type ByteStream = futures::stream::BoxStream<'static, Result<Bytes>>;
/// A body to upload, as a stream.
pub type UploadStream = futures::stream::BoxStream<'static, std::io::Result<Bytes>>;

/// Items per request of [`list_stream`] and [`diff_stream`].
const STREAM_PAGE: usize = 1000;

/// The items of all pages, each fetched when the ones before it are used up.
fn paged<'a, T, F, Fut>(page: F) -> impl futures::Stream<Item = Result<T>> + Send + 'a
where
    T: Send + 'a,
    F: Fn(Option<String>) -> Fut + Send + 'a,
    Fut: Future<Output = Result<Page<T>>> + Send + 'a,
{
    // `Some(after)` while there may be another page.
    futures::stream::try_unfold((Some(None), page), |(state, page)| async move {
        let Some(after) = state else {
            return Ok::<_, Error>(None);
        };
        let got = page(after).await?;
        let items = futures::stream::iter(got.items.into_iter().map(Ok));
        Ok(Some((items, (got.next.map(Some), page))))
    })
    .try_flatten()
}

/// Entries under `prefix` on `reference`, as [`Repo::list`] returns them, but
/// a page at a time: memory doesn't grow with their number (design 0023).
/// Pass a commit id to get one version of a branch that may move meanwhile.
pub fn list_stream<'a>(
    repo: &'a dyn Repo,
    reference: &'a str,
    prefix: &'a str,
) -> futures::stream::BoxStream<'a, Result<(String, Entry)>> {
    paged(move |after| async move {
        repo.list_page(reference, prefix, after.as_deref(), STREAM_PAGE)
            .await
    })
    .boxed()
}

/// Differences between two refs, as [`Repo::diff`] returns them, but a page
/// at a time. The refs are resolved once, so all pages belong together.
pub fn diff_stream<'a>(
    repo: &'a dyn Repo,
    left: &'a str,
    right: &'a str,
) -> futures::stream::BoxStream<'a, Result<Change>> {
    futures::stream::once(async move {
        let (l, r) = futures::try_join!(repo.resolve(left), repo.resolve(right))?;
        let (l, r) = (Arc::new(l.to_string()), Arc::new(r.to_string()));
        Ok::<_, Error>(paged(move |after| {
            let (l, r) = (l.clone(), r.clone());
            async move { repo.diff_page(&l, &r, after.as_deref(), STREAM_PAGE).await }
        }))
    })
    .try_flatten()
    .boxed()
}

/// Git-style operations on one repository. `author`, where present, is
/// recorded on the commit created (the committer is the caller's identity).
#[async_trait]
pub trait Repo: Send + Sync + std::fmt::Debug {
    /// Default branch name.
    fn default_branch(&self) -> &str;

    /// Branch names, sorted.
    async fn branches(&self) -> Result<Vec<String>>;
    /// Create `name` at the commit `from` resolves to.
    async fn create_branch(&self, name: &str, from: &str) -> Result<CommitId>;
    /// Delete a branch.
    async fn delete_branch(&self, name: &str) -> Result<()>;
    /// Tags with their commits, sorted by name.
    async fn tags(&self) -> Result<Vec<(String, CommitId)>>;
    /// Tag the commit `reference` resolves to.
    async fn create_tag(&self, name: &str, reference: &str) -> Result<CommitId>;
    /// Delete a tag.
    async fn delete_tag(&self, name: &str) -> Result<()>;

    /// Resolve a ref expression.
    async fn resolve(&self, reference: &str) -> Result<CommitId>;
    /// One commit.
    async fn commit_info(&self, id: CommitId) -> Result<Commit>;
    /// First-parent history, newest first.
    async fn log(&self, reference: &str, limit: usize) -> Result<Vec<(CommitId, Commit)>>;
    /// First-parent commits that changed `path` (a file, and the directory
    /// `path/`; with a trailing `/` only the directory), newest first.
    async fn history(
        &self,
        reference: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<(CommitId, Commit)>>;

    /// Write an object on a branch (uncommitted).
    async fn put(
        &self,
        branch: &str,
        path: &str,
        bytes: Bytes,
        opts: &ObjectOptions,
    ) -> Result<Entry>;
    /// Like [`Repo::put`], from a byte stream (constant memory for any size).
    async fn put_stream(
        &self,
        branch: &str,
        path: &str,
        body: UploadStream,
        opts: &ObjectOptions,
    ) -> Result<Entry>;
    /// Delete a path on a branch (uncommitted).
    async fn delete(&self, branch: &str, path: &str) -> Result<()>;
    /// Bytes at `reference:path`, or `None`.
    async fn get(&self, reference: &str, path: &str) -> Result<Option<Bytes>>;
    /// The bytes `range` of `reference:path`, or `None` if there is no
    /// such object. A range outside the object is
    /// [`Error::RangeNotSatisfiable`].
    async fn get_range(
        &self,
        reference: &str,
        path: &str,
        range: crate::ByteRange,
    ) -> Result<Option<Bytes>>;
    /// Entry and a stream of the bytes at `reference:path`, or `None`.
    /// Memory use is constant for any object size; prefer this over
    /// [`Repo::get`] when the object may be large.
    async fn read_stream(&self, reference: &str, path: &str)
    -> Result<Option<(Entry, ByteStream)>>;
    /// Entry, the resolved range, and a stream of the bytes `range` of
    /// `reference:path`, or `None` if there is no such object. A range outside
    /// the object is [`Error::RangeNotSatisfiable`].
    async fn read_range(
        &self,
        reference: &str,
        path: &str,
        range: crate::ByteRange,
    ) -> Result<Option<(Entry, std::ops::Range<u64>, ByteStream)>>;
    /// Entry at `reference:path`, or `None`.
    async fn stat(&self, reference: &str, path: &str) -> Result<Option<Entry>>;
    /// Entries under `prefix` (branches include uncommitted changes).
    async fn list(&self, reference: &str, prefix: &str) -> Result<Vec<(String, Entry)>>;
    /// One page of [`Repo::list`], in path order: at most `limit` entries
    /// after `after` (design 0023). A backend may return fewer; `next` says
    /// whether there are more. Pass a commit id to get pages of one version.
    async fn list_page(
        &self,
        reference: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<(String, Entry)>> {
        let all = self.list(reference, prefix).await?;
        Ok(Page::cut(all, |(p, _)| p, after, limit))
    }
    /// One page of directory `prefix` on `reference`: files directly in it
    /// and its sub-directories (design 0006). Pass `next` back as `after`.
    async fn list_dir(
        &self,
        reference: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing>;
    /// Copy without copying bytes (uncommitted); returns how many paths.
    async fn copy(&self, branch: &str, src: &str, dst: &str, opts: &CopyOptions) -> Result<usize>;
    /// Move (copy, then delete the sources; uncommitted); returns how many paths.
    async fn rename(&self, branch: &str, src: &str, dst: &str, recursive: bool) -> Result<usize>;
    /// Delete every path under a directory (uncommitted); returns how many.
    async fn delete_prefix(&self, branch: &str, prefix: &str) -> Result<usize>;
    /// Uncommitted changes on a branch.
    async fn uncommitted(&self, branch: &str) -> Result<Vec<Change>>;
    /// Committed differences between two refs.
    async fn diff(&self, left: &str, right: &str) -> Result<Vec<Change>>;
    /// One page of [`Repo::diff`], in path order: at most `limit` changes
    /// after `after`, like [`Repo::list_page`].
    async fn diff_page(
        &self,
        left: &str,
        right: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<Change>> {
        let all = self.diff(left, right).await?;
        Ok(Page::cut(all, |c| &c.path, after, limit))
    }
    /// The best common ancestor of two refs (git's merge base), or `None`
    /// if their histories don't meet.
    async fn merge_base(&self, left: &str, right: &str) -> Result<Option<CommitId>> {
        Ok(self.ahead_behind(left, right, 1).await?.merge_base)
    }
    /// How many commits each ref has that the other doesn't, through merges,
    /// as `git rev-list --left-right --count left...right` counts them, and
    /// their merge base. Each count stops at `limit`; the merge base is
    /// always found (design 0022).
    async fn ahead_behind(&self, left: &str, right: &str, limit: usize) -> Result<AheadBehind> {
        let (l, r) = (self.resolve(left).await?, self.resolve(right).await?);
        crate::repo::relation::ahead_behind(l, r, limit, |id| async move {
            let c = self.commit_info(id).await?;
            Ok((c.generation, c.parents))
        })
        .await
    }

    /// Commit staged changes.
    async fn commit(
        &self,
        branch: &str,
        message: &str,
        metadata: BTreeMap<String, String>,
        author: Option<String>,
    ) -> Result<CommitId>;
    /// Upload bytes for a later [`Repo::commit_changes`].
    async fn upload(&self, bytes: Bytes, opts: &ObjectOptions) -> Result<Entry>;
    /// Like [`Repo::upload`], from a byte stream (constant memory for any size).
    async fn upload_stream(&self, body: UploadStream, opts: &ObjectOptions) -> Result<Entry>;
    /// Commit entries directly, bypassing staging.
    async fn commit_changes(
        &self,
        branch: &str,
        changes: BTreeMap<String, Option<Entry>>,
        message: &str,
        metadata: BTreeMap<String, String>,
        author: Option<String>,
    ) -> Result<CommitId>;
    /// Merge `source` into the clean branch `dest`.
    async fn merge(
        &self,
        source: &str,
        dest: &str,
        opts: &MergeOptions,
        author: Option<String>,
    ) -> Result<CommitId>;
    /// Discard uncommitted changes.
    async fn reset(&self, branch: &str, scope: ResetScope) -> Result<()>;
    /// Move a branch to a ref and discard uncommitted changes.
    async fn reset_hard(&self, branch: &str, to: &str) -> Result<CommitId>;
    /// Commit that undoes another (`parent` = git `-m`).
    async fn revert(
        &self,
        branch: &str,
        reference: &str,
        parent: Option<usize>,
        author: Option<String>,
    ) -> Result<CommitId>;

    /// Protected-branch patterns.
    async fn protected_branches(&self) -> Result<Vec<String>>;
    /// Replace the protected-branch patterns.
    async fn set_protected_branches(&self, patterns: Vec<String>) -> Result<()>;
    /// Days a deleted branch or tag, or a head left by `reset --hard`, stays
    /// recoverable (design 0024). 0: not at all.
    async fn recovery_window(&self) -> Result<u32> {
        Ok(0)
    }
    /// Change the recovery window, for what is deleted from now on.
    async fn set_recovery_window(&self, days: u32) -> Result<()> {
        Err(Error::invalid(
            "recovery window (not supported by this backend)",
            days.to_string(),
        ))
    }
    /// What can still be recovered, newest first: `create_branch` from its
    /// commit brings it back.
    async fn deleted_branches(&self) -> Result<Vec<Tombstone>> {
        Ok(Vec::new())
    }
    /// Stop keeping a deleted branch's commit before its window ends.
    async fn purge_deleted(&self, id: &str) -> Result<()> {
        Err(Error::NotFound(format!("deleted branch {id}")))
    }
    /// Garbage collection.
    async fn gc(&self, opts: GcOptions) -> Result<GcReport>;
    /// Integrity check (design 0007). Read-only.
    async fn fsck(&self, opts: &FsckOptions) -> Result<FsckReport>;
    /// Check commit signatures over the history of `reference` (ADR 0009),
    /// with the keys the repository (or the server) trusts.
    async fn verify_signatures(&self, reference: &str) -> Result<SignatureReport>;
}

impl Repository {
    fn as_author(&self, author: Option<String>) -> Repository {
        match author {
            Some(a) => self.with_identity(self.committer().to_owned(), Some(a)),
            None => self.clone(),
        }
    }
}

#[async_trait]
impl Repo for Repository {
    fn default_branch(&self) -> &str {
        &self.config().default_branch
    }
    async fn branches(&self) -> Result<Vec<String>> {
        Repository::branches(self).await
    }
    async fn create_branch(&self, name: &str, from: &str) -> Result<CommitId> {
        Repository::create_branch(self, name, from).await
    }
    async fn delete_branch(&self, name: &str) -> Result<()> {
        Repository::delete_branch(self, name).await
    }
    async fn tags(&self) -> Result<Vec<(String, CommitId)>> {
        Repository::tags(self).await
    }
    async fn create_tag(&self, name: &str, reference: &str) -> Result<CommitId> {
        Repository::create_tag(self, name, reference).await
    }
    async fn delete_tag(&self, name: &str) -> Result<()> {
        Repository::delete_tag(self, name).await
    }
    async fn resolve(&self, reference: &str) -> Result<CommitId> {
        Repository::resolve(self, reference).await
    }
    async fn commit_info(&self, id: CommitId) -> Result<Commit> {
        Repository::commit_info(self, id).await
    }
    async fn log(&self, reference: &str, limit: usize) -> Result<Vec<(CommitId, Commit)>> {
        Repository::log(self, reference, limit).await
    }
    async fn history(
        &self,
        reference: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<(CommitId, Commit)>> {
        Repository::history(self, reference, path, limit).await
    }
    async fn put(
        &self,
        branch: &str,
        path: &str,
        bytes: Bytes,
        opts: &ObjectOptions,
    ) -> Result<Entry> {
        Repository::put_with(self, branch, path, bytes, opts).await
    }
    async fn put_stream(
        &self,
        branch: &str,
        path: &str,
        body: UploadStream,
        opts: &ObjectOptions,
    ) -> Result<Entry> {
        Repository::put_stream(self, branch, path, body, opts).await
    }
    async fn delete(&self, branch: &str, path: &str) -> Result<()> {
        Repository::delete(self, branch, path).await
    }
    async fn get(&self, reference: &str, path: &str) -> Result<Option<Bytes>> {
        Repository::get(self, reference, path).await
    }
    async fn get_range(
        &self,
        reference: &str,
        path: &str,
        range: crate::ByteRange,
    ) -> Result<Option<Bytes>> {
        Repository::get_range(self, reference, path, range).await
    }
    async fn read_stream(
        &self,
        reference: &str,
        path: &str,
    ) -> Result<Option<(Entry, ByteStream)>> {
        Repository::read_stream(self, reference, path).await
    }
    async fn read_range(
        &self,
        reference: &str,
        path: &str,
        range: crate::ByteRange,
    ) -> Result<Option<(Entry, std::ops::Range<u64>, ByteStream)>> {
        Repository::read_range(self, reference, path, range).await
    }
    async fn stat(&self, reference: &str, path: &str) -> Result<Option<Entry>> {
        Repository::stat(self, reference, path).await
    }
    async fn list(&self, reference: &str, prefix: &str) -> Result<Vec<(String, Entry)>> {
        Repository::list(self, reference, prefix).await
    }
    async fn list_page(
        &self,
        reference: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<(String, Entry)>> {
        Repository::list_page(self, reference, prefix, after, limit).await
    }
    async fn list_dir(
        &self,
        reference: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing> {
        Repository::list_dir(self, reference, prefix, after, limit).await
    }
    async fn copy(&self, branch: &str, src: &str, dst: &str, opts: &CopyOptions) -> Result<usize> {
        Repository::copy(self, branch, src, dst, opts).await
    }
    async fn rename(&self, branch: &str, src: &str, dst: &str, recursive: bool) -> Result<usize> {
        Repository::rename(self, branch, src, dst, recursive).await
    }
    async fn delete_prefix(&self, branch: &str, prefix: &str) -> Result<usize> {
        Repository::delete_prefix(self, branch, prefix).await
    }
    async fn uncommitted(&self, branch: &str) -> Result<Vec<Change>> {
        Repository::uncommitted(self, branch).await
    }
    async fn merge_base(&self, left: &str, right: &str) -> Result<Option<CommitId>> {
        let (l, r) = (self.resolve(left).await?, self.resolve(right).await?);
        self.merge_base(l, r).await
    }
    async fn ahead_behind(&self, left: &str, right: &str, limit: usize) -> Result<AheadBehind> {
        self.ahead_behind(left, right, limit).await
    }
    async fn diff(&self, left: &str, right: &str) -> Result<Vec<Change>> {
        Repository::diff(self, left, right).await
    }
    async fn diff_page(
        &self,
        left: &str,
        right: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<Change>> {
        Repository::diff_page(self, left, right, after, limit).await
    }
    async fn commit(
        &self,
        branch: &str,
        message: &str,
        metadata: BTreeMap<String, String>,
        author: Option<String>,
    ) -> Result<CommitId> {
        self.as_author(author)
            .commit(branch, message, metadata)
            .await
    }
    async fn upload(&self, bytes: Bytes, opts: &ObjectOptions) -> Result<Entry> {
        Repository::upload_with(self, bytes, opts).await
    }
    async fn upload_stream(&self, body: UploadStream, opts: &ObjectOptions) -> Result<Entry> {
        Repository::upload_stream(self, body, opts).await
    }
    async fn commit_changes(
        &self,
        branch: &str,
        changes: BTreeMap<String, Option<Entry>>,
        message: &str,
        metadata: BTreeMap<String, String>,
        author: Option<String>,
    ) -> Result<CommitId> {
        self.as_author(author)
            .commit_changes(branch, changes, message, metadata)
            .await
    }
    async fn merge(
        &self,
        source: &str,
        dest: &str,
        opts: &MergeOptions,
        author: Option<String>,
    ) -> Result<CommitId> {
        self.as_author(author).merge(source, dest, opts).await
    }
    async fn reset(&self, branch: &str, scope: ResetScope) -> Result<()> {
        Repository::reset(self, branch, scope).await
    }
    async fn reset_hard(&self, branch: &str, to: &str) -> Result<CommitId> {
        Repository::reset_hard(self, branch, to).await
    }
    async fn revert(
        &self,
        branch: &str,
        reference: &str,
        parent: Option<usize>,
        author: Option<String>,
    ) -> Result<CommitId> {
        self.as_author(author)
            .revert(branch, reference, parent)
            .await
    }
    async fn protected_branches(&self) -> Result<Vec<String>> {
        Repository::protected_branches(self).await
    }
    async fn set_protected_branches(&self, patterns: Vec<String>) -> Result<()> {
        Repository::set_protected_branches(self, patterns).await
    }
    async fn recovery_window(&self) -> Result<u32> {
        Repository::recovery_window(self).await
    }
    async fn set_recovery_window(&self, days: u32) -> Result<()> {
        Repository::set_recovery_window(self, days).await
    }
    async fn deleted_branches(&self) -> Result<Vec<Tombstone>> {
        Repository::deleted_branches(self).await
    }
    async fn purge_deleted(&self, id: &str) -> Result<()> {
        Repository::purge_deleted(self, id).await
    }
    async fn gc(&self, opts: GcOptions) -> Result<GcReport> {
        Repository::gc(self, opts).await
    }
    async fn fsck(&self, opts: &FsckOptions) -> Result<FsckReport> {
        Repository::fsck(self, opts).await
    }
    async fn verify_signatures(&self, reference: &str) -> Result<SignatureReport> {
        Repository::verify_signatures(self, reference).await
    }
}
