//! `object_store::ObjectStore` adapter exposing one repository ref or branch.
//!
//! Wraps `Arc<dyn Repo>` so the same adapter works identically against an
//! embedded [`Repository`](crate::Repository) and a remote
//! `ledge_rs_client::RemoteRepository`. Design: `docs/design/0020-object-store-adapter.md`.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions,
};

use crate::api::Repo;
use crate::error::Result;
use crate::id::CommitId;

mod convert;
mod list;
mod multipart;
mod read;
mod write;

use convert::{STORE_NAME, not_supported};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Pinned,
    Following,
    Writable,
}

/// An [`ObjectStore`] view over a single ref expression or branch of a [`Repo`].
///
/// [`RefStore::read_only`] resolves `reference` once and pins reads to that
/// commit so multi-request reads (such as Parquet footers and column chunks)
/// never mix bytes from different commits. Use [`RefStore::at_commit`] when
/// you already have a [`CommitId`], [`RefStore::following`] to explicitly
/// track a moving ref on every request, or [`RefStore::writable`] to stage
/// uncommitted changes on a branch.
///
/// Because `ledge-rs` validates staging at commit time rather than with
/// per-key compare-and-swap on `put`, conditional write modes
/// (`PutMode::Create`, `PutMode::Update`, `CopyMode::Create`,
/// `RenameTargetMode::Create`) return [`object_store::Error::NotSupported`].
#[derive(Clone, Debug)]
pub struct RefStore {
    repo: Arc<dyn Repo>,
    reference: String,
    mode: Mode,
}

impl RefStore {
    /// Resolve `reference` once and return a read-only view pinned to that commit.
    ///
    /// Matches `read_table` and the `ledge://` `fsspec` filesystem so
    /// multi-request reads (e.g. Parquet footer then column chunks) observe one
    /// immutable snapshot. Use [`RefStore::following`] to follow a branch as
    /// it moves.
    pub async fn read_only(repo: Arc<dyn Repo>, reference: &str) -> Result<Self> {
        let commit = repo.resolve(reference).await?;
        Ok(Self::at_commit(repo, commit))
    }

    /// Read-only view pinned to a single immutable [`CommitId`].
    #[must_use]
    pub fn at_commit(repo: Arc<dyn Repo>, commit: CommitId) -> Self {
        Self {
            repo,
            reference: commit.to_string(),
            mode: Mode::Pinned,
        }
    }

    /// Read-only view that resolves `reference` on every request.
    ///
    /// Unlike [`RefStore::read_only`], this follows new commits and sees
    /// uncommitted changes on a branch. Multi-request reads over a moving
    /// branch are not snapshot-isolated.
    #[must_use]
    pub fn following(repo: Arc<dyn Repo>, reference: impl Into<String>) -> Self {
        Self {
            repo,
            reference: reference.into(),
            mode: Mode::Following,
        }
    }

    /// Read-write view over `branch`.
    ///
    /// Reads include uncommitted changes on `branch`. Writes stage uncommitted
    /// changes; callers commit explicitly via [`Repo::commit`].
    #[must_use]
    pub fn writable(repo: Arc<dyn Repo>, branch: impl Into<String>) -> Self {
        Self {
            repo,
            reference: branch.into(),
            mode: Mode::Writable,
        }
    }

    /// The target commit ID, ref expression, or branch name.
    #[must_use]
    pub fn reference(&self) -> &str {
        &self.reference
    }

    /// `true` if mutating operations are enabled (staging on a branch).
    #[must_use]
    pub fn is_writable(&self) -> bool {
        self.mode == Mode::Writable
    }

    fn ensure_writable(&self, op: &str) -> object_store::Result<()> {
        if self.is_writable() {
            Ok(())
        } else {
            Err(not_supported(&format!("{op} on read-only {self}")))
        }
    }
}

impl fmt::Display for RefStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.mode {
            Mode::Pinned => write!(f, "{STORE_NAME}({})", self.reference),
            Mode::Following => write!(f, "{STORE_NAME}({}, following)", self.reference),
            Mode::Writable => write!(f, "{STORE_NAME}({}, rw)", self.reference),
        }
    }
}

#[async_trait]
impl ObjectStore for RefStore {
    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.get_opts_impl(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        self.get_ranges_impl(location, ranges).await
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.list_impl(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.list_with_offset_impl(prefix, offset)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.list_with_delimiter_impl(prefix).await
    }

    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.put_opts_impl(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.put_multipart_opts_impl(location, &opts)
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.delete_stream_impl(locations)
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.copy_opts_impl(from, to, options).await
    }

    async fn rename_opts(
        &self,
        from: &Path,
        to: &Path,
        options: RenameOptions,
    ) -> object_store::Result<()> {
        self.rename_opts_impl(from, to, options).await
    }
}
