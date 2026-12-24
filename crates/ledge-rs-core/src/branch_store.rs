//! `object_store::ObjectStore` adapter exposing one repository ref or branch.
//!
//! Wraps `Arc<dyn Repo>` so the same adapter works identically against an
//! embedded [`Repository`](crate::Repository) and a remote
//! `ledge_rs_client::RemoteRepository`. Design: `docs/design/0020-object-store-adapter.md`.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{self, BoxStream};
use futures::{FutureExt, StreamExt, TryStreamExt};
use object_store::path::Path;
use object_store::{
    Attribute, Attributes, CopyMode, CopyOptions, Extensions, GetOptions, GetRange, GetResult,
    GetResultPayload, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMode,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions, RenameTargetMode,
    UploadPart,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::api::{Repo, UploadStream};
use crate::entry::Entry;
use crate::error::Error;
use crate::id::CommitId;
use crate::range::ByteRange;
use crate::repo::{CopyOptions as CoreCopyOptions, ObjectOptions};

const STORE_NAME: &str = "BranchStore";
/// Maximum in-flight range requests per [`ObjectStore::get_ranges`] call.
const RANGE_CONCURRENCY: usize = 8;
/// Page size for [`Repo::list_dir`] loops in [`ObjectStore::list_with_delimiter`].
const LIST_DIR_PAGE_SIZE: usize = 1000;

/// An [`ObjectStore`] view over a single ref expression or branch of a [`Repo`].
///
/// Use [`BranchStore::read_only`] or [`BranchStore::at_commit`] for read-only
/// access (including ranged Parquet reads), or [`BranchStore::writable`] to
/// stage uncommitted changes on a branch.
///
/// Because `ledge-rs` validates staging at commit time rather than with
/// per-key compare-and-swap on `put`, conditional write modes
/// (`PutMode::Create`, `PutMode::Update`, `CopyMode::Create`,
/// `RenameTargetMode::Create`) return [`object_store::Error::NotSupported`].
#[derive(Clone, Debug)]
pub struct BranchStore {
    repo: Arc<dyn Repo>,
    reference: String,
    writable: bool,
}

impl BranchStore {
    /// Read-only view of any ref expression (branch, tag, commit ID, `ref~N`).
    ///
    /// Note that a branch name resolves on each request; use
    /// [`BranchStore::at_commit`] to pin a snapshot across multiple reads.
    #[must_use]
    pub fn read_only(repo: Arc<dyn Repo>, reference: impl Into<String>) -> Self {
        Self {
            repo,
            reference: reference.into(),
            writable: false,
        }
    }

    /// Read-only view pinned to a single immutable [`CommitId`].
    #[must_use]
    pub fn at_commit(repo: Arc<dyn Repo>, commit: CommitId) -> Self {
        Self::read_only(repo, commit.to_string())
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
            writable: true,
        }
    }

    /// The target ref expression or branch name.
    #[must_use]
    pub fn reference(&self) -> &str {
        &self.reference
    }

    /// `true` if mutating operations are enabled (staging on a branch).
    #[must_use]
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    async fn head_result(
        &self,
        location: &Path,
        path: &str,
        options: &GetOptions,
    ) -> object_store::Result<GetResult> {
        let entry = self
            .repo
            .stat(&self.reference, path)
            .await
            .map_err(|e| map_error(e, location))?
            .ok_or_else(|| not_found(location))?;
        let meta = entry_to_meta(location.clone(), &entry);
        options.check_preconditions(&meta)?;
        let range = match &options.range {
            Some(r) => r.as_range(entry.size).map_err(generic)?,
            None => 0..entry.size,
        };
        Ok(GetResult {
            payload: GetResultPayload::Stream(stream::empty().boxed()),
            meta,
            range,
            attributes: entry_to_attributes(&entry),
            extensions: Extensions::default(),
        })
    }

    fn ensure_writable(&self, op: &str) -> object_store::Result<()> {
        if self.writable {
            Ok(())
        } else {
            Err(not_supported(&format!(
                "{op} on read-only BranchStore({})",
                self.reference
            )))
        }
    }
}

impl fmt::Display for BranchStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.writable {
            write!(f, "{STORE_NAME}({}, rw)", self.reference)
        } else {
            write!(f, "{STORE_NAME}({})", self.reference)
        }
    }
}

fn millis_to_system_time(mtime_ms: i64) -> SystemTime {
    // Keep within chrono::DateTime<Utc>'s valid ±262,000-year range so `.into()` cannot panic.
    const MAX_ABS_MS: u64 = 8_000_000_000_000_000;
    let abs = mtime_ms.unsigned_abs();
    if abs > MAX_ABS_MS {
        return UNIX_EPOCH;
    }
    let delta = Duration::from_millis(abs);
    if mtime_ms >= 0 {
        UNIX_EPOCH.checked_add(delta).unwrap_or(UNIX_EPOCH)
    } else {
        UNIX_EPOCH.checked_sub(delta).unwrap_or(UNIX_EPOCH)
    }
}

fn entry_to_meta(location: Path, entry: &Entry) -> ObjectMeta {
    ObjectMeta {
        location,
        last_modified: millis_to_system_time(entry.mtime_ms).into(),
        size: entry.size,
        e_tag: (!entry.checksum.is_empty()).then(|| entry.checksum.clone()),
        version: None,
    }
}

fn entry_to_attributes(entry: &Entry) -> Attributes {
    let mut attrs = Attributes::new();
    if let Some(ct) = &entry.content_type {
        attrs.insert(Attribute::ContentType, ct.clone().into());
    }
    for (k, v) in &entry.metadata {
        attrs.insert(Attribute::Metadata(k.clone().into()), v.clone().into());
    }
    attrs
}

fn attributes_to_object_options(attrs: &Attributes) -> object_store::Result<ObjectOptions> {
    let mut opts = ObjectOptions::default();
    for (k, v) in attrs {
        match k {
            Attribute::ContentType => {
                opts.content_type = Some(v.as_ref().to_owned());
            }
            Attribute::Metadata(key) => {
                opts.metadata.insert(key.to_string(), v.as_ref().to_owned());
            }
            other => return Err(not_supported(&format!("attribute {other:?}"))),
        }
    }
    Ok(opts)
}

fn map_error(err: Error, path: &Path) -> object_store::Error {
    match err {
        Error::Store(e) => e,
        Error::NotFound(_) | Error::CommitCollected(_) => object_store::Error::NotFound {
            path: path.to_string(),
            source: Box::new(err),
        },
        Error::AlreadyExists(_) => object_store::Error::AlreadyExists {
            path: path.to_string(),
            source: Box::new(err),
        },
        Error::Unauthenticated(_) => object_store::Error::Unauthenticated {
            path: path.to_string(),
            source: Box::new(err),
        },
        Error::Forbidden(_) => object_store::Error::PermissionDenied {
            path: path.to_string(),
            source: Box::new(err),
        },
        other => generic(other),
    }
}

fn generic(source: impl std::error::Error + Send + Sync + 'static) -> object_store::Error {
    object_store::Error::Generic {
        store: STORE_NAME,
        source: Box::new(source),
    }
}

fn generic_msg(msg: impl Into<String>) -> object_store::Error {
    object_store::Error::Generic {
        store: STORE_NAME,
        source: msg.into().into(),
    }
}

fn not_found(path: &Path) -> object_store::Error {
    object_store::Error::NotFound {
        path: path.to_string(),
        source: format!("object {path} not found").into(),
    }
}

fn not_supported(op: &str) -> object_store::Error {
    object_store::Error::NotSupported {
        source: format!("{STORE_NAME}: {op} is not supported").into(),
    }
}

/// Convert an `object_store` prefix to a directory prefix (`""` or `"foo/"`).
///
/// Appending `/` ensures listing `"foo"` matches `"foo/..."` and not
/// `"foo.bar/..."` or a file named `"foo"`.
fn dir_prefix(prefix: Option<&Path>) -> String {
    match prefix {
        Some(p) if !p.as_ref().is_empty() => format!("{}/", p.as_ref()),
        _ => String::new(),
    }
}

fn require_non_empty(path: &Path) -> object_store::Result<&str> {
    let s = path.as_ref();
    if s.is_empty() {
        Err(generic_msg("object path must not be empty"))
    } else {
        Ok(s)
    }
}

fn build_get_result(
    location: &Path,
    entry: &Entry,
    range: Range<u64>,
    payload: BoxStream<'static, object_store::Result<Bytes>>,
    options: &GetOptions,
) -> object_store::Result<GetResult> {
    let meta = entry_to_meta(location.clone(), entry);
    options.check_preconditions(&meta)?;
    let attributes = entry_to_attributes(entry);
    Ok(GetResult {
        payload: GetResultPayload::Stream(payload),
        meta,
        range,
        attributes,
        extensions: Extensions::default(),
    })
}

#[async_trait]
impl ObjectStore for BranchStore {
    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        let path = require_non_empty(location)?;
        if options.version.is_some() {
            return Err(not_supported("versioned get"));
        }

        if options.head {
            return self.head_result(location, path, &options).await;
        }

        let loc = location.clone();
        match options.range.clone() {
            None => {
                let (entry, byte_stream) = self
                    .repo
                    .read_stream(&self.reference, path)
                    .await
                    .map_err(|e| map_error(e, location))?
                    .ok_or_else(|| not_found(location))?;
                let range = 0..entry.size;
                let mapped = byte_stream.map_err(move |e| map_error(e, &loc)).boxed();
                build_get_result(location, &entry, range, mapped, &options)
            }
            Some(GetRange::Suffix(0)) => {
                let entry = self
                    .repo
                    .stat(&self.reference, path)
                    .await
                    .map_err(|e| map_error(e, location))?
                    .ok_or_else(|| not_found(location))?;
                let range = entry.size..entry.size;
                build_get_result(location, &entry, range, stream::empty().boxed(), &options)
            }
            Some(GetRange::Suffix(n)) => {
                match self
                    .repo
                    .read_range(&self.reference, path, ByteRange::Suffix(n))
                    .await
                {
                    Ok(Some((entry, range, byte_stream))) => {
                        let mapped = byte_stream.map_err(move |e| map_error(e, &loc)).boxed();
                        build_get_result(location, &entry, range, mapped, &options)
                    }
                    Ok(None) => Err(not_found(location)),
                    Err(Error::RangeNotSatisfiable { size: 0 }) => {
                        // `object_store` treats Suffix(n) on a 0-byte object as empty 0..0.
                        let entry = self
                            .repo
                            .stat(&self.reference, path)
                            .await
                            .map_err(|e| map_error(e, location))?
                            .ok_or_else(|| not_found(location))?;
                        if entry.size != 0 {
                            return Err(map_error(
                                Error::RangeNotSatisfiable { size: 0 },
                                location,
                            ));
                        }
                        build_get_result(location, &entry, 0..0, stream::empty().boxed(), &options)
                    }
                    Err(e) => Err(map_error(e, location)),
                }
            }
            Some(GetRange::Bounded(r)) => {
                GetRange::Bounded(r.clone()).is_valid().map_err(generic)?;
                let (entry, range, byte_stream) = self
                    .repo
                    .read_range(
                        &self.reference,
                        path,
                        ByteRange::Bounded {
                            start: r.start,
                            end: r.end,
                        },
                    )
                    .await
                    .map_err(|e| map_error(e, location))?
                    .ok_or_else(|| not_found(location))?;
                let mapped = byte_stream.map_err(move |e| map_error(e, &loc)).boxed();
                build_get_result(location, &entry, range, mapped, &options)
            }
            Some(GetRange::Offset(n)) => {
                let (entry, range, byte_stream) = self
                    .repo
                    .read_range(&self.reference, path, ByteRange::From(n))
                    .await
                    .map_err(|e| map_error(e, location))?
                    .ok_or_else(|| not_found(location))?;
                let mapped = byte_stream.map_err(move |e| map_error(e, &loc)).boxed();
                build_get_result(location, &entry, range, mapped, &options)
            }
        }
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        let path = require_non_empty(location)?;
        if ranges.is_empty() {
            let _entry = self
                .repo
                .stat(&self.reference, path)
                .await
                .map_err(|e| map_error(e, location))?
                .ok_or_else(|| not_found(location))?;
            return Ok(Vec::new());
        }
        for r in ranges {
            GetRange::Bounded(r.clone()).is_valid().map_err(generic)?;
        }

        let repo = Arc::clone(&self.repo);
        let reference = self.reference.clone();
        let loc = location.clone();
        let owned_ranges = ranges.to_vec();

        stream::iter(owned_ranges)
            .map(move |r| {
                let repo = Arc::clone(&repo);
                let reference = reference.clone();
                let loc = loc.clone();
                async move {
                    let bytes = repo
                        .get_range(
                            &reference,
                            loc.as_ref(),
                            ByteRange::Bounded {
                                start: r.start,
                                end: r.end,
                            },
                        )
                        .await
                        .map_err(|e| map_error(e, &loc))?
                        .ok_or_else(|| not_found(&loc))?;
                    Ok(bytes)
                }
            })
            .buffered(RANGE_CONCURRENCY)
            .try_collect()
            .await
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let repo = Arc::clone(&self.repo);
        let reference = self.reference.clone();
        let pfx = dir_prefix(prefix);
        let err_path = prefix.cloned().unwrap_or_default();

        stream::once(async move {
            let entries = repo
                .list(&reference, &pfx)
                .await
                .map_err(|e| map_error(e, &err_path))?;
            let items: Vec<object_store::Result<ObjectMeta>> = entries
                .into_iter()
                .map(|(key, entry)| {
                    let location = Path::parse(&key)?;
                    Ok(entry_to_meta(location, &entry))
                })
                .collect();
            Ok::<_, object_store::Error>(stream::iter(items))
        })
        .try_flatten()
        .boxed()
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let offset = offset.clone();
        self.list(prefix)
            .filter(move |res| {
                let keep = match res {
                    Ok(meta) => meta.location > offset,
                    Err(_) => true,
                };
                futures::future::ready(keep)
            })
            .boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        let pfx = dir_prefix(prefix);
        let err_path = prefix.cloned().unwrap_or_default();
        let mut objects = Vec::new();
        let mut common_prefixes = Vec::new();
        let mut after: Option<String> = None;

        loop {
            let page = self
                .repo
                .list_dir(&self.reference, &pfx, after.as_deref(), LIST_DIR_PAGE_SIZE)
                .await
                .map_err(|e| map_error(e, &err_path))?;

            for (key, entry) in page.entries {
                objects.push(entry_to_meta(Path::parse(&key)?, &entry));
            }
            for p in page.prefixes {
                common_prefixes.push(Path::parse(p.strip_suffix('/').unwrap_or(&p))?);
            }
            match page.next {
                Some(cursor) => after = Some(cursor),
                None => break,
            }
        }

        common_prefixes.sort();
        Ok(ListResult {
            common_prefixes,
            objects,
            extensions: Extensions::default(),
        })
    }

    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.ensure_writable("put")?;
        let path = require_non_empty(location)?;
        match opts.mode {
            PutMode::Overwrite => {}
            PutMode::Create => return Err(not_supported("put with PutMode::Create")),
            PutMode::Update(_) => return Err(not_supported("put with PutMode::Update")),
        }
        let obj_opts = attributes_to_object_options(&opts.attributes)?;

        let entry = if payload.as_ref().len() <= 1 {
            let bytes = payload.into_iter().next().unwrap_or_default();
            self.repo
                .put(&self.reference, path, bytes, &obj_opts)
                .await
                .map_err(|e| map_error(e, location))?
        } else {
            let body: UploadStream = stream::iter(payload.into_iter().map(Ok)).boxed();
            self.repo
                .put_stream(&self.reference, path, body, &obj_opts)
                .await
                .map_err(|e| map_error(e, location))?
        };

        Ok(PutResult {
            e_tag: (!entry.checksum.is_empty()).then_some(entry.checksum),
            version: None,
            extensions: Extensions::default(),
        })
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.ensure_writable("put_multipart")?;
        let path = require_non_empty(location)?.to_owned();
        let obj_opts = attributes_to_object_options(&opts.attributes)?;

        let (order_tx, order_rx) = mpsc::unbounded_channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let (abort_tx, abort_rx) = oneshot::channel();

        let state = UploadStreamState {
            order_rx,
            finish_rx: Some(finish_rx),
            abort_rx,
            pending: VecDeque::new(),
            current_ack: None,
        };
        let body: UploadStream = stream::try_unfold(state, next_upload_chunk).boxed();

        let repo = Arc::clone(&self.repo);
        let branch = self.reference.clone();
        let handle =
            tokio::spawn(async move { repo.put_stream(&branch, &path, body, &obj_opts).await });

        Ok(Box::new(BranchStoreMultipartUpload {
            location: location.clone(),
            order_tx: Some(order_tx),
            finish_tx: Some(finish_tx),
            abort_tx: Some(abort_tx),
            handle: Some(handle),
        }))
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        if !self.writable {
            let reference = self.reference.clone();
            return locations
                .map(move |_| {
                    Err(not_supported(&format!(
                        "delete on read-only BranchStore({reference})"
                    )))
                })
                .boxed();
        }
        let repo = Arc::clone(&self.repo);
        let branch = self.reference.clone();
        locations
            .then(move |res| {
                let repo = Arc::clone(&repo);
                let branch = branch.clone();
                async move {
                    let loc = res?;
                    let path = require_non_empty(&loc)?;
                    repo.delete(&branch, path)
                        .await
                        .map_err(|e| map_error(e, &loc))?;
                    Ok(loc)
                }
            })
            .boxed()
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.ensure_writable("copy")?;
        let src = require_non_empty(from)?;
        let dst = require_non_empty(to)?;
        match options.mode {
            CopyMode::Overwrite => {}
            CopyMode::Create => return Err(not_supported("copy with CopyMode::Create")),
        }
        if src == dst {
            let _entry = self
                .repo
                .stat(&self.reference, src)
                .await
                .map_err(|e| map_error(e, from))?
                .ok_or_else(|| not_found(from))?;
            return Ok(());
        }
        self.repo
            .copy(
                &self.reference,
                src,
                dst,
                &CoreCopyOptions {
                    source_ref: None,
                    recursive: false,
                },
            )
            .await
            .map(|_| ())
            .map_err(|e| map_error(e, from))
    }

    async fn rename_opts(
        &self,
        from: &Path,
        to: &Path,
        options: RenameOptions,
    ) -> object_store::Result<()> {
        self.ensure_writable("rename")?;
        let src = require_non_empty(from)?;
        let dst = require_non_empty(to)?;
        match options.target_mode {
            RenameTargetMode::Overwrite => {}
            RenameTargetMode::Create => {
                return Err(not_supported("rename with RenameTargetMode::Create"));
            }
        }
        if src == dst {
            let _entry = self
                .repo
                .stat(&self.reference, src)
                .await
                .map_err(|e| map_error(e, from))?
                .ok_or_else(|| not_found(from))?;
            return Ok(());
        }
        self.repo
            .rename(&self.reference, src, dst, false)
            .await
            .map(|_| ())
            .map_err(|e| map_error(e, from))
    }
}

type PartPayload = (PutPayload, oneshot::Sender<()>);

struct UploadStreamState {
    order_rx: mpsc::UnboundedReceiver<oneshot::Receiver<PartPayload>>,
    finish_rx: Option<oneshot::Receiver<()>>,
    abort_rx: oneshot::Receiver<()>,
    pending: VecDeque<Bytes>,
    current_ack: Option<oneshot::Sender<()>>,
}

fn aborted_err() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "multipart upload aborted")
}

async fn next_upload_chunk(
    mut state: UploadStreamState,
) -> io::Result<Option<(Bytes, UploadStreamState)>> {
    loop {
        if let Some(chunk) = state.pending.pop_front() {
            return Ok(Some((chunk, state)));
        }
        // Release the previous part's UploadPart future once all its chunks were yielded.
        if let Some(ack_tx) = state.current_ack.take() {
            let _ = ack_tx.send(());
        }

        let next_part = tokio::select! {
            biased;
            _ = &mut state.abort_rx => return Err(aborted_err()),
            part = state.order_rx.recv() => part,
        };

        if let Some(part_rx) = next_part {
            let (payload, ack_tx) = tokio::select! {
                biased;
                _ = &mut state.abort_rx => return Err(aborted_err()),
                res = part_rx => res.map_err(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "upload part dropped")
                })?,
            };
            state.pending.extend(payload);
            state.current_ack = Some(ack_tx);
            continue;
        }

        // Order channel closed: treat as clean EOF only if `complete()` signaled `finish_tx`.
        let Some(finish_rx) = state.finish_rx.take() else {
            return Err(aborted_err());
        };
        if finish_rx.await.is_ok() {
            return Ok(None);
        }
        return Err(aborted_err());
    }
}

#[derive(Debug)]
struct BranchStoreMultipartUpload {
    location: Path,
    order_tx: Option<mpsc::UnboundedSender<oneshot::Receiver<PartPayload>>>,
    finish_tx: Option<oneshot::Sender<()>>,
    abort_tx: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<crate::Result<Entry>>>,
}

impl Drop for BranchStoreMultipartUpload {
    fn drop(&mut self) {
        if self.handle.is_some()
            && let Some(abort_tx) = self.abort_tx.take()
        {
            let _ = abort_tx.send(());
        }
    }
}

#[async_trait]
impl MultipartUpload for BranchStoreMultipartUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        let Some(order_tx) = &self.order_tx else {
            return futures::future::ready(Err(generic_msg("multipart upload already finished")))
                .boxed();
        };
        let (part_tx, part_rx) = oneshot::channel();
        let (ack_tx, ack_rx) = oneshot::channel();
        // Enqueue synchronously so concurrent polling (`try_join_all`) preserves part order.
        if order_tx.send(part_rx).is_err() {
            return futures::future::ready(Err(generic_msg("multipart upload stream closed")))
                .boxed();
        }
        async move {
            part_tx
                .send((data, ack_tx))
                .map_err(|_| generic_msg("multipart upload stream closed"))?;
            ack_rx
                .await
                .map_err(|_| generic_msg("multipart upload failed while streaming part"))
        }
        .boxed()
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        if let Some(finish_tx) = self.finish_tx.take() {
            let _ = finish_tx.send(());
        }
        // Dropping order_tx closes order_rx so the stream finishes after queued parts drain.
        self.order_tx.take();

        let handle = self
            .handle
            .take()
            .ok_or_else(|| generic_msg("multipart upload already finished"))?;
        let entry = handle.await?.map_err(|e| map_error(e, &self.location))?;
        self.abort_tx.take();
        Ok(PutResult {
            e_tag: (!entry.checksum.is_empty()).then_some(entry.checksum),
            version: None,
            extensions: Extensions::default(),
        })
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        // Signal abort_tx immediately so any wait on an unpolled UploadPart wakes up.
        if let Some(abort_tx) = self.abort_tx.take() {
            let _ = abort_tx.send(());
        }
        self.finish_tx.take();
        self.order_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
        Ok(())
    }
}
