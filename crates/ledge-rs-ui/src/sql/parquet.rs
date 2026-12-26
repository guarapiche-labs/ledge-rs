//! Ranged Parquet table registration over [`ledge_rs_core::RefStore`] (#51).
//!
//! Registers each Parquet file in `DataFusion` as a `ListingTable` backed by a
//! byte-budgeted `RefStore`, so previews and selective queries fetch only the
//! Parquet footer and the row groups / column chunks they need instead of
//! buffering whole files in memory.

use std::fmt::{self, Write as _};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use datafusion::common::TableReference;
use datafusion::datasource::file_format::parquet::ParquetFormat;
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::datasource::object_store::ObjectStoreUrl;
use datafusion::error::DataFusionError;
use datafusion::object_store::path::Path;
use datafusion::object_store::{
    self, CopyOptions, GetOptions, GetRange, GetResult, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions,
};
use datafusion::prelude::SessionContext;
use futures::stream::BoxStream;
use ledge_rs_core::{CommitId, RefStore, Repo};

use super::SqlError;

/// Footer range hint for `DataFusion`'s Parquet reader (matches SQL Studio's
/// `PEEK_BYTES`, avoiding a 512 KiB default tail read on smaller files).
pub(super) const METADATA_SIZE_HINT: usize = 64 * 1024;

const PINNED_HOST: &str = "pinned";
const LIVE_HOST: &str = "live";

/// Shared context for registering Parquet tables over a repository ref.
pub(crate) struct ParquetContext {
    /// Repository handle backing `RefStore`.
    pub(crate) repo: Arc<dyn Repo>,
    /// Original ref expression (used only for uncommitted files via `RefStore::following`).
    pub(crate) reference: String,
    /// Resolved commit (used for committed files via `RefStore::at_commit`).
    pub(crate) commit: CommitId,
    /// Remaining byte budget for all ranged Parquet reads in this query.
    pub(crate) budget: u64,
    /// Display string for the total UI query input cap (e.g. `"32.0 MiB"`).
    pub(crate) limit_label: String,
}

#[derive(Debug)]
struct InputLimitExceeded;

impl fmt::Display for InputLimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UI query input byte limit exceeded")
    }
}

impl std::error::Error for InputLimitExceeded {}

/// Atomic per-query byte budget shared across all `RefStore` adapters in a session.
#[derive(Debug)]
pub(super) struct ReadBudget {
    used: AtomicU64,
    limit: u64,
    exceeded: AtomicBool,
    limit_label: String,
}

impl ReadBudget {
    pub(super) fn new(limit: u64, limit_label: String) -> Self {
        Self {
            used: AtomicU64::new(0),
            limit,
            exceeded: AtomicBool::new(false),
            limit_label,
        }
    }

    fn charge(&self, bytes: u64) -> object_store::Result<()> {
        let res = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                let next = cur.checked_add(bytes)?;
                (next <= self.limit).then_some(next)
            });
        if res.is_ok() {
            Ok(())
        } else {
            self.exceeded.store(true, Ordering::Release);
            Err(Self::exceeded_err())
        }
    }

    fn exceeded_err() -> object_store::Error {
        object_store::Error::Generic {
            store: "ledge-ui",
            source: Box::new(InputLimitExceeded),
        }
    }

    pub(super) fn is_exceeded(&self) -> bool {
        self.exceeded.load(Ordering::Acquire)
    }

    pub(super) fn limit_error(&self) -> SqlError {
        SqlError::Input(format!(
            "the tables in this query read over {} in total, the most the UI reads \
             for one query; query larger files from Python (ledgers, or ledge:// \
             paths with DuckDB or Polars)",
            self.limit_label
        ))
    }
}

/// Read-only [`ObjectStore`] wrapper that enforces a shared [`ReadBudget`] on
/// data reads (`get_opts` and `get_ranges`) while passing metadata calls through.
#[derive(Debug)]
struct BudgetedStore {
    inner: RefStore,
    budget: Arc<ReadBudget>,
}

impl fmt::Display for BudgetedStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BudgetedStore({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for BudgetedStore {
    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        if options.head {
            return self.inner.get_opts(location, options).await;
        }
        if self.budget.is_exceeded() {
            return Err(ReadBudget::exceeded_err());
        }
        // Charge bounded ranges before hitting storage so an over-budget request is never issued.
        let charged_up_front = match &options.range {
            Some(GetRange::Bounded(r)) => {
                self.budget.charge(r.end.saturating_sub(r.start))?;
                true
            }
            _ => false,
        };
        let res = self.inner.get_opts(location, options).await?;
        if !charged_up_front {
            let actual = res.range.end.saturating_sub(res.range.start);
            self.budget.charge(actual)?;
        }
        Ok(res)
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        let total = ranges
            .iter()
            .try_fold(0u64, |acc, r| {
                acc.checked_add(r.end.saturating_sub(r.start))
            })
            .unwrap_or(u64::MAX);
        self.budget.charge(total)?;
        self.inner.get_ranges(location, ranges).await
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }

    async fn rename_opts(
        &self,
        from: &Path,
        to: &Path,
        options: RenameOptions,
    ) -> object_store::Result<()> {
        self.inner.rename_opts(from, to, options).await
    }
}

/// Register the pinned (and, if needed, live-following) `RefStore` adapters on `ctx`
/// sharing one [`ReadBudget`].
pub(super) fn register_stores(
    ctx: &SessionContext,
    parquet: &ParquetContext,
    need_live: bool,
) -> Result<Arc<ReadBudget>, SqlError> {
    let budget = Arc::new(ReadBudget::new(parquet.budget, parquet.limit_label.clone()));

    let pinned_url = ObjectStoreUrl::parse(format!("ledge://{PINNED_HOST}/"))
        .map_err(|e| SqlError::Execution(e.to_string()))?;
    let pinned_store = Arc::new(BudgetedStore {
        inner: RefStore::at_commit(Arc::clone(&parquet.repo), parquet.commit),
        budget: Arc::clone(&budget),
    });
    ctx.register_object_store(pinned_url.as_ref(), pinned_store);

    if need_live {
        let live_url = ObjectStoreUrl::parse(format!("ledge://{LIVE_HOST}/"))
            .map_err(|e| SqlError::Execution(e.to_string()))?;
        let live_store = Arc::new(BudgetedStore {
            inner: RefStore::following(Arc::clone(&parquet.repo), parquet.reference.clone()),
            budget: Arc::clone(&budget),
        });
        ctx.register_object_store(live_url.as_ref(), live_store);
    }

    Ok(budget)
}

/// Percent-encode a repository path for [`ListingTableUrl::parse`] so spaces,
/// `#`, `?`, `%`, and non-ASCII bytes round-trip through `Path::from_url_path`.
fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Whether `path` round-trips losslessly through [`ListingTableUrl::parse`] and
/// `object_store::path::Path` without dot-segment or empty-segment normalization.
///
/// `ledge-rs-core` allows literal `.`, `..`, and `//` in object keys, while
/// `url::Url::parse` collapses dot segments (`x/../y.parquet` -> `y.parquet`).
/// Keys that return `false` must fall back to reading the exact key via `Repo::get`.
pub(crate) fn can_stream_path(path: &str) -> bool {
    if path.is_empty()
        || path
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return false;
    }
    let url_str = format!("ledge://{PINNED_HOST}/{}", encode_path(path));
    ListingTableUrl::parse(&url_str).is_ok_and(|u| u.prefix().as_ref() == path)
}

/// Register a single Parquet file in `ctx` as `TableReference::bare(name)`.
pub(super) async fn register_table(
    ctx: &SessionContext,
    name: &str,
    path: &str,
    size: u64,
    uncommitted: bool,
    budget: &ReadBudget,
    classify: impl Fn(&DataFusionError) -> SqlError,
) -> Result<(), SqlError> {
    if size == 0 {
        return Err(SqlError::Read(format!("{name}: empty Parquet file")));
    }
    let host = if uncommitted { LIVE_HOST } else { PINNED_HOST };
    let url_str = format!(
        "ledge://{host}/{}",
        encode_path(path.trim_start_matches('/'))
    );
    let table_url =
        ListingTableUrl::parse(&url_str).map_err(|e| SqlError::Read(format!("{name}: {e}")))?;
    if table_url.prefix().as_ref() != path {
        return Err(SqlError::Read(format!(
            "{name}: path cannot be represented losslessly for ranged reads"
        )));
    }

    let format = ParquetFormat::default().with_metadata_size_hint(Some(METADATA_SIZE_HINT));
    // Empty extension filter accepts `.parquet`, `.pq`, and uppercase variants.
    let listing_options = ListingOptions::new(Arc::new(format)).with_file_extension("");

    let schema = listing_options
        .infer_schema(&ctx.state(), &table_url)
        .await
        .map_err(|e| {
            if budget.is_exceeded() {
                budget.limit_error()
            } else {
                match classify(&e) {
                    SqlError::Read(msg) => SqlError::Read(format!("{name}: {msg}")),
                    other => other,
                }
            }
        })?;

    let config = ListingTableConfig::new(table_url)
        .with_listing_options(listing_options)
        .with_schema(schema);
    let table = ListingTable::try_new(config).map_err(|e| SqlError::Execution(e.to_string()))?;
    ctx.register_table(TableReference::bare(name), Arc::new(table))
        .map_err(|e| SqlError::Execution(e.to_string()))?;
    Ok(())
}
