//! A test object store with S3-like latency (design 0019, "Tests").
//!
//! It wraps `InMemory`, adds a fixed delay per operation (reads, writes and
//! listings each have their own), and can make a chosen put **ambiguous**:
//! applied, but reported as failed, like a request whose response was lost.
//! Latency can be switched off while a test sets up its data.
#![allow(dead_code)] // each test binary uses part of it

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

/// Per-operation delays.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Latency {
    /// `get` and `head` (conditional or not).
    pub(crate) read: Duration,
    /// `put` (any mode), `copy` and multipart uploads.
    pub(crate) write: Duration,
    /// A listing, before its first result.
    pub(crate) list: Duration,
}

impl Latency {
    /// No delay: only pauses and ambiguous puts.
    pub(crate) const NONE: Self = Self {
        read: Duration::ZERO,
        write: Duration::ZERO,
        list: Duration::ZERO,
    };
    /// Roughly S3 in the same region: 15 ms reads, 30 ms writes and listings.
    pub(crate) const S3: Self = Self {
        read: Duration::from_millis(15),
        write: Duration::from_millis(30),
        list: Duration::from_millis(30),
    };
}

/// `InMemory` with latency, ambiguous puts and paused reads/writes/listings.
#[derive(Debug)]
pub(crate) struct SlowStore {
    inner: Arc<InMemory>,
    latency: Latency,
    enabled: AtomicBool,
    /// The next put whose path contains this is applied, then fails.
    ambiguous: Mutex<Option<String>>,
    /// A read to pause: path substring, matching reads to let through first.
    pause: Mutex<Option<(String, usize, Arc<Pause>)>>,
    /// A put to pause before applying: path substring, matching puts to skip.
    pause_put: Mutex<Option<(String, usize, Arc<Pause>)>>,
    /// A list to pause before returning: exact prefix, matching lists to skip.
    pause_list: Mutex<Option<(String, usize, Arc<Pause>)>>,
}

/// A paused read (see [`SlowStore::pause_get`]): `reached` fires when the
/// read is held, and the read goes on after `release`.
#[derive(Debug, Default)]
pub(crate) struct Pause {
    pub(crate) reached: tokio::sync::Notify,
    pub(crate) release: tokio::sync::Notify,
}

impl SlowStore {
    /// A store with `latency`, switched on.
    pub(crate) fn new(latency: Latency) -> Arc<Self> {
        Self::over(Arc::new(InMemory::new()), latency)
    }

    /// A store with `latency` over `inner`, which other handles may use
    /// directly (without the latency or pauses).
    pub(crate) fn over(inner: Arc<InMemory>, latency: Latency) -> Arc<Self> {
        Arc::new(Self {
            inner,
            latency,
            enabled: AtomicBool::new(true),
            ambiguous: Mutex::new(None),
            pause: Mutex::new(None),
            pause_put: Mutex::new(None),
            pause_list: Mutex::new(None),
        })
    }

    /// Hold a read of a path containing `needle`, after letting `skip` such
    /// reads through, until the returned pause is released.
    pub(crate) fn pause_get(&self, needle: &str, skip: usize) -> Arc<Pause> {
        let p = Arc::new(Pause::default());
        *self.pause.lock().unwrap() = Some((needle.to_owned(), skip, p.clone()));
        p
    }

    /// Hold a put to a path containing `needle` *before* it reaches the store,
    /// after letting `skip` such puts through, until the returned pause is released.
    pub(crate) fn pause_put(&self, needle: &str, skip: usize) -> Arc<Pause> {
        let p = Arc::new(Pause::default());
        *self.pause_put.lock().unwrap() = Some((needle.to_owned(), skip, p.clone()));
        p
    }

    /// Hold a list with exact `prefix`, after letting `skip` matching lists
    /// through, until the returned pause is released.
    pub(crate) fn pause_list_exact(&self, prefix: &str, skip: usize) -> Arc<Pause> {
        let p = Arc::new(Pause::default());
        *self.pause_list.lock().unwrap() = Some((prefix.to_owned(), skip, p.clone()));
        p
    }

    fn take_pause_from(
        slot: &Mutex<Option<(String, usize, Arc<Pause>)>>,
        candidate: &str,
        exact: bool,
    ) -> Option<Arc<Pause>> {
        let mut armed = slot.lock().unwrap();
        let (needle, skip, _) = armed.as_mut()?;
        let matched = if exact {
            candidate == needle.as_str()
        } else {
            candidate.contains(needle.as_str())
        };
        if !matched {
            return None;
        }
        if *skip > 0 {
            *skip -= 1;
            return None;
        }
        armed.take().map(|(_, _, p)| p)
    }

    fn take_pause(&self, location: &Path) -> Option<Arc<Pause>> {
        Self::take_pause_from(&self.pause, location.as_ref(), false)
    }

    /// Switch the latency on or off (setting up data is faster without it).
    pub(crate) fn set_latency(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    /// Make the next put to a path containing `needle` ambiguous: the store
    /// applies it, and the caller gets an error.
    pub(crate) fn ambiguous_put(&self, needle: &str) {
        *self.ambiguous.lock().unwrap() = Some(needle.to_owned());
    }

    async fn delay(&self, d: Duration) {
        if self.enabled.load(Ordering::Relaxed) {
            tokio::time::sleep(d).await;
        }
    }

    fn take_ambiguous(&self, location: &Path) -> bool {
        let mut armed = self.ambiguous.lock().unwrap();
        if armed
            .as_deref()
            .is_some_and(|n| location.as_ref().contains(n))
        {
            *armed = None;
            true
        } else {
            false
        }
    }
}

impl std::fmt::Display for SlowStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SlowStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for SlowStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.delay(self.latency.write).await;
        if let Some(p) = Self::take_pause_from(&self.pause_put, location.as_ref(), false) {
            p.reached.notify_one();
            p.release.notified().await;
        }
        let res = self.inner.put_opts(location, payload, opts).await;
        if res.is_ok() && self.take_ambiguous(location) {
            return Err(object_store::Error::Generic {
                store: "SlowStore",
                source: "connection reset after the put was applied".into(),
            });
        }
        res
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.delay(self.latency.write).await;
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.delay(self.latency.read).await;
        if let Some(p) = self.take_pause(location) {
            p.reached.notify_one();
            p.release.notified().await;
        }
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let d = self
            .enabled
            .load(Ordering::Relaxed)
            .then_some(self.latency.list);
        let pause = prefix.and_then(|p| Self::take_pause_from(&self.pause_list, p.as_ref(), true));
        let inner = self.inner.clone();
        let prefix = prefix.cloned();
        futures::stream::once(async move {
            if let Some(d) = d {
                tokio::time::sleep(d).await;
            }
            if let Some(p) = pause {
                p.reached.notify_one();
                p.release.notified().await;
            }
            inner.list(prefix.as_ref())
        })
        .flatten()
        .boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.delay(self.latency.list).await;
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.delay(self.latency.write).await;
        self.inner.copy_opts(from, to, options).await
    }
}
