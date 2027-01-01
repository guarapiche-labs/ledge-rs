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

/// A kind of request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Get,
    Put,
    List,
    Delete,
}

/// One request starting (`done: false`) or finishing. A listing and a delete
/// are only recorded when they start.
#[derive(Clone, Debug)]
pub(crate) struct Event {
    pub(crate) op: Op,
    pub(crate) path: String,
    pub(crate) done: bool,
}

/// A request to pause: its kind, a path substring, and how many matching ones
/// to let through first.
type Armed = (Op, String, usize, Arc<Pause>);

/// `InMemory` with latency, ambiguous puts, paused requests and a record of
/// every request.
#[derive(Debug)]
pub(crate) struct SlowStore {
    inner: Arc<InMemory>,
    latency: Latency,
    enabled: AtomicBool,
    /// The next put whose path contains this is applied, then fails.
    ambiguous: Mutex<Option<String>>,
    pauses: Arc<Mutex<Vec<Armed>>>,
    events: Arc<Mutex<Vec<Event>>>,
}

/// A paused request (see [`SlowStore::pause`]): `reached` fires when it is
/// held, before it reaches the store, and it goes on after `release`.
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
            pauses: Arc::default(),
            events: Arc::default(),
        })
    }

    /// Hold a read of a path containing `needle`, after letting `skip` such
    /// reads through, until the returned pause is released.
    pub(crate) fn pause_get(&self, needle: &str, skip: usize) -> Arc<Pause> {
        self.pause(Op::Get, needle, skip)
    }

    /// Hold a get, a put or a listing the same way. Several can be armed.
    pub(crate) fn pause(&self, op: Op, needle: &str, skip: usize) -> Arc<Pause> {
        let p = Arc::new(Pause::default());
        let armed = (op, needle.to_owned(), skip, p.clone());
        self.pauses.lock().unwrap().push(armed);
        p
    }

    /// Every request since the last call.
    pub(crate) fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    fn record(&self, op: Op, location: &Path, done: bool) {
        record(&self.events, op, location, done);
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

fn record(events: &Mutex<Vec<Event>>, op: Op, location: &Path, done: bool) {
    let path = location.to_string();
    events.lock().unwrap().push(Event { op, path, done });
}

/// Wait if a pause is armed for this request.
async fn hold(pauses: &Mutex<Vec<Armed>>, op: Op, location: &Path) {
    let held = {
        let mut armed = pauses.lock().unwrap();
        let hit = armed
            .iter()
            .position(|(o, needle, ..)| *o == op && location.as_ref().contains(needle.as_str()));
        match hit {
            Some(i) if armed[i].2 == 0 => Some(armed.remove(i).3),
            Some(i) => {
                armed[i].2 -= 1;
                None
            }
            None => None,
        }
    };
    if let Some(p) = held {
        p.reached.notify_one();
        p.release.notified().await;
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
        self.record(Op::Put, location, false);
        self.delay(self.latency.write).await;
        hold(&self.pauses, Op::Put, location).await;
        let res = self.inner.put_opts(location, payload, opts).await;
        self.record(Op::Put, location, true);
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
        self.record(Op::Get, location, false);
        self.delay(self.latency.read).await;
        hold(&self.pauses, Op::Get, location).await;
        let res = self.inner.get_opts(location, options).await;
        self.record(Op::Get, location, true);
        res
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let events = self.events.clone();
        let locations = locations.inspect(move |l| {
            if let Ok(l) = l {
                record(&events, Op::Delete, l, false);
            }
        });
        self.inner.delete_stream(locations.boxed())
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let d = self
            .enabled
            .load(Ordering::Relaxed)
            .then_some(self.latency.list);
        let inner = self.inner.clone();
        let prefix = prefix.cloned();
        let pauses = self.pauses.clone();
        let events = self.events.clone();
        futures::stream::once(async move {
            let at = prefix.clone().unwrap_or_default();
            record(&events, Op::List, &at, false);
            if let Some(d) = d {
                tokio::time::sleep(d).await;
            }
            hold(&pauses, Op::List, &at).await;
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
