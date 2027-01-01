//! Thin, instrumented layer over [`object_store`].
//!
//! Every byte ledge reads or writes goes through [`Store`], which gives us:
//! - the three write modes the design needs (overwrite, create-only, compare-and-swap);
//! - request counters, so experiments can report the cost of each operation;
//! - optional injected latency, to make races likely in tests against `InMemory`.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt, TryStreamExt};
use object_store::path::Path;
use object_store::{
    ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, UpdateVersion, WriteMultipart,
};

use crate::error::{Error, Result};

/// Bodies up to this size are written with one PUT; larger ones use multipart.
const SINGLE_PUT_MAX: usize = 8 << 20;
/// Multipart part size (S3 allows 5 MiB..5 GiB, up to 10,000 parts).
const PART_SIZE: usize = 8 << 20;
/// Parts uploaded concurrently.
const PART_CONCURRENCY: usize = 4;

/// Opaque version token of a stored object, used for compare-and-swap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    e_tag: Option<String>,
    version: Option<String>,
}

impl Version {
    fn update(&self) -> UpdateVersion {
        UpdateVersion {
            e_tag: self.e_tag.clone(),
            version: self.version.clone(),
        }
    }
}

/// Request counters. Read them with [`Store::stats`].
#[derive(Debug, Default)]
struct Counters {
    gets: AtomicU64,
    puts: AtomicU64,
    lists: AtomicU64,
    deletes: AtomicU64,
    bytes_read: AtomicU64,
    bytes_written: AtomicU64,
    cas_conflicts: AtomicU64,
    rng: AtomicU64,
}

/// A snapshot of request counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// GET requests (including not-found).
    pub gets: u64,
    /// PUT requests (including rejected conditional PUTs).
    pub puts: u64,
    /// LIST pages requested.
    pub lists: u64,
    /// DELETE requests.
    pub deletes: u64,
    /// Payload bytes read.
    pub bytes_read: u64,
    /// Payload bytes written.
    pub bytes_written: u64,
    /// Conditional writes rejected because the object had changed.
    pub cas_conflicts: u64,
}

impl Stats {
    /// Total requests.
    #[must_use]
    pub fn requests(&self) -> u64 {
        self.gets + self.puts + self.lists + self.deletes
    }
}

impl std::ops::Sub for Stats {
    type Output = Stats;
    fn sub(self, o: Stats) -> Stats {
        Stats {
            gets: self.gets - o.gets,
            puts: self.puts - o.puts,
            lists: self.lists - o.lists,
            deletes: self.deletes - o.deletes,
            bytes_read: self.bytes_read - o.bytes_read,
            bytes_written: self.bytes_written - o.bytes_written,
            cas_conflicts: self.cas_conflicts - o.cas_conflicts,
        }
    }
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} req (GET {}, PUT {}, LIST {}, DEL {})",
            self.requests(),
            self.gets,
            self.puts,
            self.lists,
            self.deletes
        )
    }
}

/// An object store scoped to one repository's storage namespace.
#[derive(Clone)]
pub struct Store {
    inner: Arc<dyn ObjectStore>,
    root: String,
    counters: Arc<Counters>,
    latency: Option<(Duration, Duration)>,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("inner", &self.inner.to_string())
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Scope `inner` to the storage namespace `root` (e.g. `"repos/my-repo"`; may be empty).
    pub fn new(inner: Arc<dyn ObjectStore>, root: impl Into<String>) -> Self {
        Self {
            inner,
            root: root.into().trim_matches('/').to_owned(),
            counters: Arc::default(),
            latency: None,
        }
    }

    /// Add a random delay in `[min, max]` before every request (testing only).
    #[must_use]
    pub fn with_latency(mut self, min: Duration, max: Duration) -> Self {
        self.latency = Some((min, max));
        self
    }

    /// Current request counters (shared by all clones of this store).
    #[must_use]
    pub fn stats(&self) -> Stats {
        let c = &self.counters;
        Stats {
            gets: c.gets.load(Ordering::Relaxed),
            puts: c.puts.load(Ordering::Relaxed),
            lists: c.lists.load(Ordering::Relaxed),
            deletes: c.deletes.load(Ordering::Relaxed),
            bytes_read: c.bytes_read.load(Ordering::Relaxed),
            bytes_written: c.bytes_written.load(Ordering::Relaxed),
            cas_conflicts: c.cas_conflicts.load(Ordering::Relaxed),
        }
    }

    fn path(&self, key: &str) -> Path {
        if self.root.is_empty() {
            Path::from(key)
        } else {
            Path::from(format!("{}/{key}", self.root))
        }
    }

    /// Full object-store [`Path`] for a repository-relative `key`.
    #[must_use]
    pub fn object_path(&self, key: &str) -> Path {
        self.path(key)
    }

    async fn delay(&self) {
        if let Some((min, max)) = self.latency {
            // Cheap deterministic-enough jitter without pulling in an RNG.
            let n = self.counters.rng.fetch_add(1, Ordering::Relaxed);
            let h = blake3::hash(&n.to_le_bytes());
            let r = u64::from_le_bytes(h.as_bytes()[..8].try_into().expect("8 bytes"));
            let span =
                u64::try_from(max.saturating_sub(min).as_micros().max(1)).unwrap_or(u64::MAX);
            tokio::time::sleep(min + Duration::from_micros(r % span)).await;
        }
    }

    /// Read an object. `Ok(None)` if it does not exist.
    pub async fn get(&self, key: &str) -> Result<Option<(Bytes, Version)>> {
        self.delay().await;
        self.counters.gets.fetch_add(1, Ordering::Relaxed);
        match self.inner.get(&self.path(key)).await {
            Ok(r) => {
                let version = Version {
                    e_tag: r.meta.e_tag.clone(),
                    version: r.meta.version.clone(),
                };
                let bytes = r.bytes().await?;
                self.counters
                    .bytes_read
                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                Ok(Some((bytes, version)))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn put_mode(
        &self,
        key: &str,
        bytes: Bytes,
        mode: PutMode,
    ) -> Result<object_store::PutResult, object_store::Error> {
        self.delay().await;
        self.counters.puts.fetch_add(1, Ordering::Relaxed);
        self.counters
            .bytes_written
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        let opts = PutOptions {
            mode,
            ..PutOptions::default()
        };
        self.inner
            .put_opts(&self.path(key), PutPayload::from(bytes), opts)
            .await
    }

    /// Unconditional write (last writer wins).
    pub async fn put(&self, key: &str, bytes: Bytes) -> Result<()> {
        self.put_mode(key, bytes, PutMode::Overwrite).await?;
        Ok(())
    }

    /// Create-only write. `Ok(false)` if the key already exists.
    pub async fn put_if_absent(&self, key: &str, bytes: Bytes) -> Result<bool> {
        Ok(self.put_if_absent_version(key, bytes).await?.is_some())
    }

    /// Create-only write returning the created object's [`Version`].
    /// `Ok(None)` if the key already exists.
    pub async fn put_if_absent_version(&self, key: &str, bytes: Bytes) -> Result<Option<Version>> {
        match self.put_mode(key, bytes, PutMode::Create).await {
            Ok(r) => Ok(Some(Version {
                e_tag: r.e_tag,
                version: r.version,
            })),
            Err(object_store::Error::AlreadyExists { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Compare-and-swap. `Ok(None)` if the object is no longer at `expected`.
    pub async fn put_if_match(
        &self,
        key: &str,
        bytes: Bytes,
        expected: &Version,
    ) -> Result<Option<Version>> {
        match self
            .put_mode(key, bytes, PutMode::Update(expected.update()))
            .await
        {
            Ok(r) => Ok(Some(Version {
                e_tag: r.e_tag,
                version: r.version,
            })),
            // AlreadyExists: object_store's mapping of S3's 409 ConditionalRequestConflict.
            Err(
                object_store::Error::Precondition { .. }
                | object_store::Error::AlreadyExists { .. },
            ) => {
                self.counters.cas_conflicts.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Keys (relative to the namespace) under `prefix`, in no particular order.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.delay().await;
        let full = self.path(prefix.trim_end_matches('/'));
        let strip = if self.root.is_empty() {
            0
        } else {
            self.root.len() + 1
        };
        let metas: Vec<_> = self.inner.list(Some(&full)).try_collect().await?;
        // S3 returns up to 1000 keys per LIST page.
        self.counters
            .lists
            .fetch_add(metas.len().div_ceil(1000).max(1) as u64, Ordering::Relaxed);
        Ok(metas
            .into_iter()
            .map(|m| m.location.as_ref()[strip..].to_owned())
            .collect())
    }

    /// Like [`Store::list`], with each object's size and last-modified time (Unix ms).
    pub async fn list_meta(&self, prefix: &str) -> Result<Vec<(String, u64, i64)>> {
        self.delay().await;
        let full = self.path(prefix.trim_end_matches('/'));
        let strip = if self.root.is_empty() {
            0
        } else {
            self.root.len() + 1
        };
        let metas: Vec<_> = self.inner.list(Some(&full)).try_collect().await?;
        self.counters
            .lists
            .fetch_add(metas.len().div_ceil(1000).max(1) as u64, Ordering::Relaxed);
        Ok(metas
            .into_iter()
            .map(|m| {
                (
                    m.location.as_ref()[strip..].to_owned(),
                    m.size,
                    m.last_modified.timestamp_millis(),
                )
            })
            .collect())
    }

    /// Stream an object's bytes. `Ok(None)` if it does not exist.
    pub async fn get_stream(
        &self,
        key: &str,
    ) -> Result<Option<(u64, BoxStream<'static, Result<Bytes>>)>> {
        self.delay().await;
        self.counters.gets.fetch_add(1, Ordering::Relaxed);
        match self.inner.get(&self.path(key)).await {
            Ok(r) => {
                let size = r.meta.size;
                self.counters.bytes_read.fetch_add(size, Ordering::Relaxed);
                Ok(Some((size, r.into_stream().map_err(Error::from).boxed())))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// A stream of the bytes `range` of `key` (`range` must be non-empty and
    /// start before the end of the object), or `None` if it doesn't exist.
    pub async fn get_range_stream(
        &self,
        key: &str,
        range: std::ops::Range<u64>,
    ) -> Result<Option<BoxStream<'static, Result<Bytes>>>> {
        self.delay().await;
        self.counters.gets.fetch_add(1, Ordering::Relaxed);
        let len = range.end.saturating_sub(range.start);
        let opts = object_store::GetOptions {
            range: Some(range.into()),
            ..Default::default()
        };
        match self.inner.get_opts(&self.path(key), opts).await {
            Ok(r) => {
                self.counters.bytes_read.fetch_add(len, Ordering::Relaxed);
                Ok(Some(r.into_stream().map_err(Error::from).boxed()))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Write a byte stream to `key` (overwrite), hashing it on the way.
    /// Up to 8 MiB is buffered and written with one PUT; beyond that the
    /// upload switches to multipart (8 MiB parts, 4 in flight), so memory
    /// stays bounded for any size. Returns `(size, BLAKE3 hash)`.
    pub async fn put_stream<S>(&self, key: &str, mut body: S) -> Result<(u64, blake3::Hash)>
    where
        S: Stream<Item = std::io::Result<Bytes>> + Unpin + Send,
    {
        self.delay().await;
        let path = self.path(key);
        let mut hasher = blake3::Hasher::new();
        let mut size: u64 = 0;
        let mut buffered: Vec<Bytes> = Vec::new();
        let mut buffered_len = 0usize;
        let mut multipart: Option<WriteMultipart> = None;
        while let Some(chunk) = body.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    if let Some(w) = multipart {
                        let _ = w.abort().await;
                    }
                    return Err(Error::Io(e));
                }
            };
            hasher.update(&chunk);
            size += chunk.len() as u64;
            if let Some(w) = multipart.as_mut() {
                w.wait_for_capacity(PART_CONCURRENCY).await?;
                w.put(chunk);
                continue;
            }
            buffered_len += chunk.len();
            buffered.push(chunk);
            if buffered_len > SINGLE_PUT_MAX {
                let upload = self.inner.put_multipart(&path).await?;
                let mut w = WriteMultipart::new_with_chunk_size(upload, PART_SIZE);
                for c in buffered.drain(..) {
                    w.put(c);
                }
                multipart = Some(w);
            }
        }
        self.counters
            .bytes_written
            .fetch_add(size, Ordering::Relaxed);
        if let Some(w) = multipart {
            // parts + initiate + complete
            self.counters
                .puts
                .fetch_add(2 + size.div_ceil(PART_SIZE as u64), Ordering::Relaxed);
            w.finish().await?;
        } else {
            self.counters.puts.fetch_add(1, Ordering::Relaxed);
            let payload: PutPayload = buffered.into_iter().collect();
            self.inner.put(&path, payload).await?;
        }
        Ok((size, hasher.finalize()))
    }

    /// Names of the "directories" directly under `prefix` (one LIST with delimiter).
    pub async fn list_dirs(&self, prefix: &str) -> Result<Vec<String>> {
        self.delay().await;
        self.counters.lists.fetch_add(1, Ordering::Relaxed);
        let full = self.path(prefix.trim_end_matches('/'));
        let r = self.inner.list_with_delimiter(Some(&full)).await?;
        Ok(r.common_prefixes
            .into_iter()
            .filter_map(|p| p.filename().map(str::to_owned))
            .collect())
    }

    /// Whether `key` exists (one HEAD request).
    pub async fn exists(&self, key: &str) -> Result<bool> {
        self.delay().await;
        self.counters.gets.fetch_add(1, Ordering::Relaxed);
        match self.inner.head(&self.path(key)).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Delete an object (missing objects are not an error).
    pub async fn delete(&self, key: &str) -> Result<()> {
        self.delay().await;
        self.counters.deletes.fetch_add(1, Ordering::Relaxed);
        match self.inner.delete(&self.path(key)).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
