//! A local-directory object store that supports compare-and-swap.
//!
//! `object_store`'s `LocalFileSystem` writes atomically (temp file + rename)
//! and supports create-only writes, but not `PutMode::Update`. ledge needs
//! that for branch refs, so this wrapper adds it:
//!
//! 1. take an exclusive OS lock on `<root>/.ledge-cas.lock` (`flock`; works
//!    across threads and processes on one host, **not** on network filesystems);
//! 2. compare the object's current ETag with the expected one;
//! 3. write through `LocalFileSystem` (atomic rename), then release the lock.
//!
//! Only conditional updates take the lock; reads, listings and other writes
//! go straight to `LocalFileSystem`. Meant for development, tests and
//! single-host deployments; use S3 for anything shared.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::ops::Range;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use object_store::local::LocalFileSystem;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMode, PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions,
    Result,
};

const LOCK_FILE: &str = ".ledge-cas.lock";

/// Local directory store with compare-and-swap (see module docs).
#[derive(Debug)]
pub struct LocalStore {
    inner: LocalFileSystem,
    lock_path: PathBuf,
}

impl fmt::Display for LocalStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LocalStore({})", self.inner)
    }
}

impl LocalStore {
    /// Store rooted at `root` (created if missing).
    pub fn new(root: impl AsRef<FsPath>) -> Result<Self> {
        let root = root.as_ref();
        std::fs::create_dir_all(root).map_err(|e| generic(&e))?;
        Ok(Self {
            inner: LocalFileSystem::new_with_prefix(root)?,
            lock_path: root.join(LOCK_FILE),
        })
    }

    /// Convenience: the store as `Arc<dyn ObjectStore>`.
    pub fn arc(root: impl AsRef<FsPath>) -> Result<Arc<dyn ObjectStore>> {
        Ok(Arc::new(Self::new(root)?))
    }

    async fn lock(&self) -> Result<File> {
        let path = self.lock_path.clone();
        tokio::task::spawn_blocking(move || {
            let f = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(|e| generic(&e))?;
            f.lock().map_err(|e| generic(&e))?;
            Ok(f)
        })
        .await
        .map_err(|e| object_store::Error::JoinError { source: e })?
    }
}

fn generic(e: &std::io::Error) -> object_store::Error {
    object_store::Error::Generic {
        store: "LocalStore",
        source: e.to_string().into(),
    }
}

#[async_trait]
impl ObjectStore for LocalStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        let PutMode::Update(expected) = &opts.mode else {
            return self.inner.put_opts(location, payload, opts).await;
        };
        let expected = expected.clone();
        let _guard = self.lock().await?; // released on drop (also on error)
        let current = match self.inner.head(location).await {
            Ok(m) => m,
            Err(object_store::Error::NotFound { source, .. }) => {
                return Err(object_store::Error::Precondition {
                    path: location.to_string(),
                    source,
                });
            }
            Err(e) => return Err(e),
        };
        if expected.e_tag.is_some() && current.e_tag != expected.e_tag {
            return Err(object_store::Error::Precondition {
                path: location.to_string(),
                source: format!("etag {:?} != expected {:?}", current.e_tag, expected.e_tag).into(),
            });
        }
        let opts = PutOptions {
            mode: PutMode::Overwrite,
            ..opts
        };
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(&self, location: &Path, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }

    async fn rename_opts(&self, from: &Path, to: &Path, options: RenameOptions) -> Result<()> {
        self.inner.rename_opts(from, to, options).await
    }
}
