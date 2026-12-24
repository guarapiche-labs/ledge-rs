//! `ledgers.Repository`: one repository, embedded or served by `ledge-server`.

use std::collections::BTreeMap;
use std::sync::Arc;

#[cfg(not(feature = "tables"))]
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use ledge_rs_core as core;
use ledge_rs_core::Repo;
use object_store::ObjectStore;
use object_store::memory::InMemory;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};

use crate::block;
#[cfg(feature = "tables")]
use crate::dataframes;
use crate::errors::{LedgeError, invalid_argument, to_py};
#[cfg(feature = "tables")]
use crate::row_diff::{RowDiff, Rows, tables_to_py};
use crate::runtime;
use crate::stores::{azure_store, client, s3_store};

/// Uploads in flight at once in `commit_files`.
const UPLOAD_CONCURRENCY: usize = 16;

fn strategy(s: &str) -> PyResult<core::MergeStrategy> {
    match s {
        "fail" => Ok(core::MergeStrategy::Fail),
        "source-wins" | "source_wins" => Ok(core::MergeStrategy::SourceWins),
        "dest-wins" | "dest_wins" => Ok(core::MergeStrategy::DestWins),
        other => Err(invalid_argument(format!(
            "unknown strategy {other:?}; use 'fail', 'source-wins' or 'dest-wins'"
        ))),
    }
}

fn change_kind(c: &core::Change) -> &'static str {
    match (&c.left, &c.right) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        _ => "changed",
    }
}

/// A ledge repository: Git-style branches, commits and merges over object storage.
///
/// Embedded (`in_memory`, `local`, `s3`, `azure`) or served by ledge-server (`connect`);
/// the methods are the same.
#[pyclass(frozen, module = "ledgers")]
pub(crate) struct Repository {
    pub(crate) inner: Arc<dyn Repo>,
    /// "embedded" or the server URL.
    pub(crate) location: String,
}

impl Repository {
    fn embedded(
        py: Python<'_>,
        store: Arc<dyn ObjectStore>,
        prefix: &str,
        create: bool,
        default_branch: &str,
        committer: &str,
        location: String,
    ) -> PyResult<Self> {
        let opts = core::RepoOptions {
            committer: committer.to_owned(),
            ..core::RepoOptions::default()
        };
        let repo = if create {
            block(
                py,
                core::Repository::create(
                    store,
                    prefix,
                    default_branch,
                    core::TreeConfig::default(),
                    opts,
                ),
            )?
        } else {
            block(py, core::Repository::open(store, prefix, opts))?
        };
        Ok(Self {
            inner: Arc::new(repo),
            location,
        })
    }
}

#[pymethods]
impl Repository {
    /// A new, empty repository held in memory (for tests and experiments).
    #[staticmethod]
    #[pyo3(signature = (default_branch = "main", committer = "ledgers"))]
    fn in_memory(py: Python<'_>, default_branch: &str, committer: &str) -> PyResult<Self> {
        Self::embedded(
            py,
            Arc::new(InMemory::new()),
            "",
            true,
            default_branch,
            committer,
            "memory".into(),
        )
    }

    /// Open (or, with `create=True`, create) a repository in a local directory.
    ///
    /// Safe for several processes on one host; not for network filesystems.
    #[staticmethod]
    #[pyo3(signature = (path, prefix = "", *, create = false, default_branch = "main", committer = "ledgers"))]
    #[allow(clippy::needless_pass_by_value)] // PyO3 extracts an owned PathBuf
    fn local(
        py: Python<'_>,
        path: std::path::PathBuf,
        prefix: &str,
        create: bool,
        default_branch: &str,
        committer: &str,
    ) -> PyResult<Self> {
        let store = core::LocalStore::arc(&path).map_err(|e| LedgeError::new_err(e.to_string()))?;
        let location = format!("file://{}", path.display());
        Self::embedded(
            py,
            store,
            prefix,
            create,
            default_branch,
            committer,
            location,
        )
    }

    /// Open (or, with `create=True`, create) a repository in an S3 bucket under `prefix`.
    ///
    /// Unset arguments fall back to the standard `AWS_*` environment variables.
    #[staticmethod]
    #[pyo3(signature = (
        bucket, prefix, *, create = false, endpoint = None, region = None,
        access_key_id = None, secret_access_key = None, allow_http = false,
        default_branch = "main", committer = "ledgers"
    ))]
    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    fn s3(
        py: Python<'_>,
        bucket: &str,
        prefix: &str,
        create: bool,
        endpoint: Option<&str>,
        region: Option<&str>,
        access_key_id: Option<&str>,
        secret_access_key: Option<&str>,
        allow_http: bool,
        default_branch: &str,
        committer: &str,
    ) -> PyResult<Self> {
        let store = s3_store(
            bucket,
            endpoint,
            region,
            access_key_id,
            secret_access_key,
            allow_http,
        )?;
        let location = format!("s3://{bucket}/{prefix}");
        Self::embedded(
            py,
            store,
            prefix,
            create,
            default_branch,
            committer,
            location,
        )
    }

    /// Open (or, with `create=True`, create) a repository in an Azure Blob
    /// Storage / ADLS Gen2 container under `prefix`.
    ///
    /// Unset arguments fall back to the standard `AZURE_*` environment
    /// variables: `AZURE_STORAGE_ACCOUNT_NAME`, and workload identity
    /// (`AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_FEDERATED_TOKEN_FILE`),
    /// a client secret, a SAS, a key, or managed identity.
    /// `use_emulator=True` targets Azurite.
    #[staticmethod]
    #[pyo3(signature = (
        container, prefix, *, create = false, account = None, access_key = None,
        use_emulator = false, default_branch = "main", committer = "ledgers"
    ))]
    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    fn azure(
        py: Python<'_>,
        container: &str,
        prefix: &str,
        create: bool,
        account: Option<&str>,
        access_key: Option<&str>,
        use_emulator: bool,
        default_branch: &str,
        committer: &str,
    ) -> PyResult<Self> {
        let store = azure_store(container, account, access_key, use_emulator)?;
        let location = format!("az://{container}/{prefix}");
        Self::embedded(
            py,
            store,
            prefix,
            create,
            default_branch,
            committer,
            location,
        )
    }

    /// Connect to repository `repo` on a ledge-server at `url`.
    ///
    /// Credentials: `token` (OIDC bearer), `token_file` (re-read per request,
    /// e.g. a Kubernetes projected service-account token), or
    /// `access_key_id` + `secret` (service principal). Without arguments they
    /// come from `LEDGE_TOKEN`, `LEDGE_TOKEN_FILE` or
    /// `LEDGE_ACCESS_KEY_ID` + `LEDGE_SECRET_ACCESS_KEY`. The committer is the
    /// authenticated identity.
    #[staticmethod]
    #[pyo3(signature = (
        url, repo, *, token = None, token_file = None, access_key_id = None, secret = None,
        create = false, default_branch = "main"
    ))]
    #[allow(clippy::too_many_arguments)]
    fn connect(
        py: Python<'_>,
        url: &str,
        repo: &str,
        token: Option<String>,
        token_file: Option<std::path::PathBuf>,
        access_key_id: Option<String>,
        secret: Option<String>,
        create: bool,
        default_branch: &str,
    ) -> PyResult<Self> {
        let client = client(url, token, token_file, access_key_id, secret)?;
        let remote = if create {
            block(py, client.create_repo(repo, default_branch))?
        } else {
            block(py, client.repo(repo))?
        };
        Ok(Self {
            inner: Arc::new(remote),
            location: url.to_owned(),
        })
    }

    /// Name of the default branch.
    #[getter]
    fn default_branch(&self) -> String {
        self.inner.default_branch().to_owned()
    }

    /// Protected-branch patterns (they accept only merges).
    fn protected_branches(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        block(py, self.inner.protected_branches())
    }

    /// Replace the protected-branch patterns (`*` and `?` globs).
    fn set_protected_branches(&self, py: Python<'_>, patterns: Vec<String>) -> PyResult<()> {
        block(py, self.inner.set_protected_branches(patterns))
    }

    /// Branch names, sorted.
    fn branches(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        block(py, self.inner.branches())
    }

    /// Create `name` at the commit `source` points to. Returns that commit id.
    #[pyo3(signature = (name, source = None))]
    fn create_branch(&self, py: Python<'_>, name: &str, source: Option<&str>) -> PyResult<String> {
        let source = source.map_or_else(|| self.inner.default_branch().to_owned(), str::to_owned);
        Ok(block(py, self.inner.create_branch(name, &source))?.to_string())
    }

    /// Delete a branch and its uncommitted changes.
    fn delete_branch(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        block(py, self.inner.delete_branch(name))
    }

    /// Tag the commit `reference` points to.
    fn create_tag(&self, py: Python<'_>, name: &str, reference: &str) -> PyResult<String> {
        Ok(block(py, self.inner.create_tag(name, reference))?.to_string())
    }

    /// Tags as `{name: commit_id}`.
    fn tags(&self, py: Python<'_>) -> PyResult<BTreeMap<String, String>> {
        Ok(block(py, self.inner.tags())?
            .into_iter()
            .map(|(n, c)| (n, c.to_string()))
            .collect())
    }

    /// Delete a tag.
    fn delete_tag(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        block(py, self.inner.delete_tag(name))
    }

    /// Commit id a ref expression resolves to (`main`, `v1`, `main~2`, `abc123`…).
    fn resolve(&self, py: Python<'_>, reference: &str) -> PyResult<String> {
        Ok(block(py, self.inner.resolve(reference))?.to_string())
    }

    /// Write `data` to `path` on `branch` (uncommitted until `commit`).
    ///
    /// `data` is `bytes`, or a table (a Polars, pandas, PyArrow or DuckDB
    /// frame, or anything with `__arrow_c_stream__`), written like
    /// `write_table` with its defaults.
    #[pyo3(signature = (branch, path, data, *, content_type = None, metadata = None))]
    fn put(
        &self,
        py: Python<'_>,
        branch: &str,
        path: &str,
        data: &Bound<'_, PyAny>,
        content_type: Option<String>,
        metadata: Option<BTreeMap<String, String>>,
    ) -> PyResult<()> {
        let opts = core::ObjectOptions {
            content_type,
            metadata: metadata.unwrap_or_default(),
        };
        #[cfg(feature = "tables")]
        {
            let args = dataframes::TableArgs::default();
            self.put_content(
                py,
                branch,
                path,
                dataframes::content(py, path, data, &args)?,
                &opts,
            )
        }
        #[cfg(not(feature = "tables"))]
        {
            let bytes = Bytes::copy_from_slice(&data.extract::<pyo3::pybacked::PyBackedBytes>()?);
            block(py, self.inner.put(branch, path, bytes, &opts)).map(|_| ())
        }
    }

    /// Write a table (a DataFrame) to `path` on `branch` (uncommitted until
    /// `commit`).
    ///
    /// `data` is anything that exports the Arrow `PyCapsule` interface
    /// (`__arrow_c_stream__`): a Polars, pandas (2.2+, or older with
    /// pyarrow installed), PyArrow or DuckDB table. It is streamed: one
    /// record batch at a time is encoded and uploaded, with the GIL released.
    ///
    /// The format comes from the extension: `.csv`, `.tsv`,
    /// `.json`/`.jsonl`/`.ndjson` (JSON lines), and Parquet for `.parquet`
    /// and any other path. Parquet is Snappy-compressed unless
    /// `compression` is `"none"`, `"gzip"`, `"lz4"`, `"zstd"` or
    /// `"brotli"` (with an optional `compression_level`); `row_group_size`
    /// sets its rows per row group.
    ///
    /// The same data with the same settings gives the same bytes, so writing
    /// it again changes nothing. Row and column order are kept as they are.
    ///
    /// A pandas index is dropped unless `index=True` (then it is written as
    /// columns). A column the format can't store is cast (a list column in
    /// CSV becomes JSON text) with a `TypeCoercionWarning`; `strict=True`
    /// raises instead. Types with no meaningful cast (unions) raise.
    #[cfg(feature = "tables")]
    #[pyo3(signature = (
        branch, path, data, *, compression = None, compression_level = None,
        row_group_size = None, index = false, strict = false, content_type = None,
        metadata = None
    ))]
    #[allow(clippy::too_many_arguments)] // Python keyword arguments
    fn write_table(
        &self,
        py: Python<'_>,
        branch: &str,
        path: &str,
        data: &Bound<'_, PyAny>,
        compression: Option<String>,
        compression_level: Option<i32>,
        row_group_size: Option<usize>,
        index: bool,
        strict: bool,
        content_type: Option<String>,
        metadata: Option<BTreeMap<String, String>>,
    ) -> PyResult<()> {
        if data.extract::<pyo3::pybacked::PyBackedBytes>().is_ok() {
            return Err(pyo3::exceptions::PyTypeError::new_err(
                "write_table takes a table (DataFrame); use put for bytes",
            ));
        }
        let args = dataframes::TableArgs {
            compression,
            compression_level,
            row_group_size,
            index,
            strict,
        };
        let content = dataframes::content(py, path, data, &args)?;
        let opts = core::ObjectOptions {
            content_type,
            metadata: metadata.unwrap_or_default(),
        };
        self.put_content(py, branch, path, content, &opts)
    }

    /// Read the table at `path` on `reference` (a branch, tag, commit id or
    /// expression such as `main~3`), pinned to the commit it resolves to:
    /// uncommitted changes on a branch are not read.
    ///
    /// Returns a `TableReader`: pass it to `polars.DataFrame(...)`,
    /// `pyarrow.table(...)` (then `.to_pandas()`), `duckdb.from_arrow(...)`
    /// or anything else that takes an Arrow stream. Rows stream from storage
    /// as they are consumed. The format comes from the extension, as for
    /// `write_table`. With `columns`, only those columns, in that order; for
    /// Parquet, only their bytes are fetched (ranged reads).
    #[cfg(feature = "tables")]
    #[pyo3(signature = (reference, path, *, columns = None))]
    fn read_table(
        &self,
        py: Python<'_>,
        reference: &str,
        path: &str,
        columns: Option<Vec<String>>,
    ) -> PyResult<dataframes::TableReader> {
        dataframes::read_table(py, self.inner.clone(), reference, path, columns)
    }

    /// Metadata of `path` on `reference` as a dict, or `None`.
    fn stat<'py>(
        &self,
        py: Python<'py>,
        reference: &str,
        path: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let Some(e) = block(py, self.inner.stat(reference, path))? else {
            return Ok(None);
        };
        let d = PyDict::new(py);
        d.set_item("path", path)?;
        d.set_item("size", e.size)?;
        d.set_item("checksum", e.checksum)?;
        d.set_item("content_type", e.content_type)?;
        d.set_item("mtime_ms", e.mtime_ms)?;
        d.set_item("metadata", e.metadata)?;
        d.set_item("address", e.address)?;
        Ok(Some(d))
    }

    /// Discard uncommitted changes on `branch`: all, those under `prefix`, or one `path`.
    #[pyo3(signature = (branch, *, prefix = None, path = None))]
    fn reset(
        &self,
        py: Python<'_>,
        branch: &str,
        prefix: Option<String>,
        path: Option<String>,
    ) -> PyResult<()> {
        let scope = match (prefix, path) {
            (None, None) => core::ResetScope::All,
            (Some(p), None) => core::ResetScope::Prefix(p),
            (None, Some(p)) => core::ResetScope::Path(p),
            (Some(_), Some(_)) => {
                return Err(invalid_argument("pass prefix or path, not both"));
            }
        };
        block(py, self.inner.reset(branch, scope))
    }

    /// Point `branch` at `to` and discard its uncommitted changes (git `reset --hard`).
    fn reset_hard(&self, py: Python<'_>, branch: &str, to: &str) -> PyResult<String> {
        Ok(block(py, self.inner.reset_hard(branch, to))?.to_string())
    }

    /// New commit on `branch` undoing `reference` (git `revert`; `parent` is git's `-m`).
    #[pyo3(signature = (branch, reference, parent = None, *, author = None))]
    fn revert(
        &self,
        py: Python<'_>,
        branch: &str,
        reference: &str,
        parent: Option<usize>,
        author: Option<String>,
    ) -> PyResult<String> {
        Ok(block(py, self.inner.revert(branch, reference, parent, author))?.to_string())
    }

    /// Delete `path` on `branch` (uncommitted until `commit`). With
    /// `recursive=True`, delete every path under the directory `path` and
    /// return how many (0 if none).
    #[pyo3(signature = (branch, path, *, recursive = false))]
    fn delete(
        &self,
        py: Python<'_>,
        branch: &str,
        path: &str,
        recursive: bool,
    ) -> PyResult<Option<usize>> {
        if recursive {
            return block(py, self.inner.delete_prefix(branch, path)).map(Some);
        }
        block(py, self.inner.delete(branch, path)).map(|()| None)
    }

    /// Copy `src` to `dst` on `branch` without copying bytes (uncommitted).
    /// `source_ref` reads the source elsewhere (e.g. `"main~3"`);
    /// `recursive` copies a directory. Returns how many paths were copied.
    #[pyo3(signature = (branch, src, dst, *, source_ref = None, recursive = false))]
    fn copy(
        &self,
        py: Python<'_>,
        branch: &str,
        src: &str,
        dst: &str,
        source_ref: Option<String>,
        recursive: bool,
    ) -> PyResult<usize> {
        let opts = core::CopyOptions {
            source_ref,
            recursive,
        };
        block(py, self.inner.copy(branch, src, dst, &opts))
    }

    /// Move (rename) `src` to `dst` on `branch` without copying bytes
    /// (uncommitted). Returns how many paths moved.
    #[pyo3(signature = (branch, src, dst, *, recursive = false))]
    fn r#move(
        &self,
        py: Python<'_>,
        branch: &str,
        src: &str,
        dst: &str,
        recursive: bool,
    ) -> PyResult<usize> {
        block(py, self.inner.rename(branch, src, dst, recursive))
    }

    /// Bytes at `path` on `reference` (a branch includes uncommitted changes), or `None`.
    ///
    /// With `start` and/or `end`, only that part is fetched: the result is
    /// `get(reference, path)[start:end]` without downloading the rest. A
    /// negative `start` (without `end`) counts from the end of the object.
    #[pyo3(signature = (reference, path, start = None, end = None))]
    fn get<'py>(
        &self,
        py: Python<'py>,
        reference: &str,
        path: &str,
        start: Option<i64>,
        end: Option<i64>,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let range = match (start, end) {
            (None, None) => {
                let data = block(py, self.inner.get(reference, path))?;
                return Ok(data.map(|b| PyBytes::new(py, &b)));
            }
            (Some(s), None) if s < 0 => core::ByteRange::Suffix(s.unsigned_abs()),
            (s, e) => {
                let s = u64::try_from(s.unwrap_or(0)).map_err(|_| {
                    pyo3::exceptions::PyValueError::new_err("negative start needs end=None")
                })?;
                match e {
                    None => core::ByteRange::From(s),
                    Some(e) => {
                        let e = u64::try_from(e).map_err(|_| {
                            pyo3::exceptions::PyValueError::new_err("end must not be negative")
                        })?;
                        if e <= s {
                            // like slicing: an empty range is empty, if the object exists
                            return Ok(block(py, self.inner.stat(reference, path))?
                                .map(|_| PyBytes::new(py, b"")));
                        }
                        core::ByteRange::Bounded { start: s, end: e }
                    }
                }
            }
        };
        let repo = self.inner.clone();
        let got = py
            .detach(|| runtime().block_on(async { repo.get_range(reference, path, range).await }));
        match got {
            Ok(data) => Ok(data.map(|b| PyBytes::new(py, &b))),
            // like slicing: past the end is empty
            Err(core::Error::RangeNotSatisfiable { .. }) => Ok(Some(PyBytes::new(py, b""))),
            Err(e) => Err(to_py(e)),
        }
    }

    /// Paths under `prefix` on `reference`, sorted. With `recursive=False`,
    /// only the directory `prefix`: its files and its sub-directories (which
    /// end in `/`). With `detail=True`, dicts instead of paths: `path`,
    /// `type` (`"file"` or `"directory"`) and, for files, `size`,
    /// `checksum`, `content_type`, `mtime_ms` and `metadata`.
    #[pyo3(signature = (reference, prefix = "", *, recursive = true, detail = false))]
    fn list<'py>(
        &self,
        py: Python<'py>,
        reference: &str,
        prefix: &str,
        recursive: bool,
        detail: bool,
    ) -> PyResult<Bound<'py, PyList>> {
        let (mut files, mut dirs) = (Vec::new(), Vec::new());
        if recursive {
            files = block(py, self.inner.list(reference, prefix))?;
        } else {
            let mut after: Option<String> = None;
            loop {
                let page = block(
                    py,
                    self.inner
                        .list_dir(reference, prefix, after.as_deref(), 1000),
                )?;
                files.extend(page.entries);
                dirs.extend(page.prefixes);
                match page.next {
                    Some(n) => after = Some(n),
                    None => break,
                }
            }
        }
        let mut items: Vec<(String, Option<core::Entry>)> = files
            .into_iter()
            .map(|(p, e)| (p, Some(e)))
            .chain(dirs.into_iter().map(|d| (d, None)))
            .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0));
        let out = PyList::empty(py);
        for (path, entry) in items {
            if !detail {
                out.append(path)?;
                continue;
            }
            let d = PyDict::new(py);
            d.set_item("path", &path)?;
            match entry {
                Some(e) => {
                    d.set_item("type", "file")?;
                    d.set_item("size", e.size)?;
                    d.set_item("checksum", e.checksum)?;
                    d.set_item("content_type", e.content_type)?;
                    d.set_item("mtime_ms", e.mtime_ms)?;
                    d.set_item("metadata", e.metadata)?;
                }
                None => d.set_item("type", "directory")?,
            }
            out.append(d)?;
        }
        Ok(out)
    }

    /// Commit uncommitted changes on `branch`. Returns the commit id.
    #[pyo3(signature = (branch, message, metadata = None, *, author = None))]
    fn commit(
        &self,
        py: Python<'_>,
        branch: &str,
        message: &str,
        metadata: Option<BTreeMap<String, String>>,
        author: Option<String>,
    ) -> PyResult<String> {
        Ok(block(
            py,
            self.inner
                .commit(branch, message, metadata.unwrap_or_default(), author),
        )?
        .to_string())
    }

    /// Upload `files` and commit them to `branch` in one atomic step,
    /// bypassing staging. A value is `bytes`, a table (written like
    /// `write_table` with its defaults, by the path's extension), or `None`
    /// to delete the path. Returns the commit id.
    #[pyo3(signature = (branch, files, message, metadata = None, *, author = None))]
    fn commit_files(
        &self,
        py: Python<'_>,
        branch: &str,
        files: BTreeMap<String, Option<Bound<'_, PyAny>>>,
        message: &str,
        metadata: Option<BTreeMap<String, String>>,
        author: Option<String>,
    ) -> PyResult<String> {
        let repo = self.inner.clone();
        #[cfg(feature = "tables")]
        {
            let files = dataframes::contents(py, files)?;
            let fut = async move {
                // Upload concurrently (#189), bounded; tables stream (#300).
                let changes: BTreeMap<String, Option<core::Entry>> = futures::stream::iter(files)
                    .map(|(path, content)| {
                        let repo = repo.clone();
                        async move {
                            let entry = match content {
                                Some(c) => Some(dataframes::upload(repo, c).await?),
                                None => None,
                            };
                            Ok::<_, dataframes::Failed>((path, entry))
                        }
                    })
                    .buffer_unordered(UPLOAD_CONCURRENCY)
                    .try_collect()
                    .await?;
                Ok(repo
                    .commit_changes(
                        branch,
                        changes,
                        message,
                        metadata.unwrap_or_default(),
                        author,
                    )
                    .await?)
            };
            Ok(dataframes::run(py, fut)?.to_string())
        }
        #[cfg(not(feature = "tables"))]
        {
            let files: BTreeMap<String, Option<Vec<u8>>> = files
                .into_iter()
                .map(|(p, d)| Ok((p, d.map(|d| d.extract::<Vec<u8>>()).transpose()?)))
                .collect::<PyResult<_>>()?;
            let fut = async move {
                // Upload concurrently (#189): with ~25 ms per request, 200 files
                // take ~0.3 s instead of ~5 s. Bounded, so memory and connections
                // stay flat for big batches.
                let changes: BTreeMap<String, Option<core::Entry>> = futures::stream::iter(files)
                    .map(|(path, data)| {
                        let repo = repo.clone();
                        async move {
                            let entry = match data {
                                Some(d) => Some(
                                    repo.upload(Bytes::from(d), &core::ObjectOptions::default())
                                        .await?,
                                ),
                                None => None,
                            };
                            Ok::<_, core::Error>((path, entry))
                        }
                    })
                    .buffer_unordered(UPLOAD_CONCURRENCY)
                    .try_collect()
                    .await?;
                repo.commit_changes(
                    branch,
                    changes,
                    message,
                    metadata.unwrap_or_default(),
                    author,
                )
                .await
            };
            Ok(block(py, fut)?.to_string())
        }
    }

    /// Merge `source` into branch `dest`. `strategy`: 'fail', 'source-wins' or 'dest-wins'.
    #[pyo3(signature = (source, dest, strategy = "fail", message = "", *, author = None))]
    fn merge(
        &self,
        py: Python<'_>,
        source: &str,
        dest: &str,
        strategy: &str,
        message: &str,
        author: Option<String>,
    ) -> PyResult<String> {
        let opts = core::MergeOptions {
            strategy: self::strategy(strategy)?,
            message: message.to_owned(),
            metadata: BTreeMap::new(),
        };
        Ok(block(py, self.inner.merge(source, dest, &opts, author))?.to_string())
    }

    /// Committed differences between two refs: list of `(path, 'added'|'removed'|'changed')`.
    fn diff(
        &self,
        py: Python<'_>,
        left: &str,
        right: &str,
    ) -> PyResult<Vec<(String, &'static str)>> {
        Ok(block(py, self.inner.diff(left, right))?
            .into_iter()
            .map(|c| {
                let k = change_kind(&c);
                (c.path, k)
            })
            .collect())
    }

    #[cfg(feature = "tables")]
    /// Row-level diff of a tabular file (CSV, TSV, Parquet, JSON lines)
    /// between the commits `left` and `right` point at: the rows only in
    /// `left` (`removed`) and only in `right` (`added`), as multisets.
    fn diff_rows(&self, py: Python<'_>, left: &str, right: &str, path: &str) -> PyResult<RowDiff> {
        let repo = self.inner.clone();
        let d = py
            .detach(|| runtime().block_on(ledge_rs_tables::diff_rows(&*repo, left, right, path)))
            .map_err(tables_to_py)?;
        Ok(RowDiff {
            columns: d.schema.fields().iter().map(|f| f.name().clone()).collect(),
            removed: Rows { batch: d.removed },
            added: Rows { batch: d.added },
        })
    }

    /// Uncommitted changes on `branch`: list of `(path, kind)`.
    fn uncommitted(&self, py: Python<'_>, branch: &str) -> PyResult<Vec<(String, &'static str)>> {
        Ok(block(py, self.inner.uncommitted(branch))?
            .into_iter()
            .map(|c| {
                let k = change_kind(&c);
                (c.path, k)
            })
            .collect())
    }

    /// First-parent history: list of dicts with `id`, `message`, `parents`, `committer`, `author`, `time_ms`, `metadata`.
    /// With `path`, only the commits that changed it (a file, and the directory
    /// `path/`; with a trailing `/`, only the directory).
    #[pyo3(signature = (reference, limit = 100, *, path = None))]
    fn log<'py>(
        &self,
        py: Python<'py>,
        reference: &str,
        limit: usize,
        path: Option<&str>,
    ) -> PyResult<Vec<Bound<'py, PyDict>>> {
        let commits = match path {
            Some(path) => block(py, self.inner.history(reference, path, limit))?,
            None => block(py, self.inner.log(reference, limit))?,
        };
        commits
            .into_iter()
            .map(|(id, c)| {
                let d = PyDict::new(py);
                d.set_item("id", id.to_string())?;
                d.set_item("message", c.message)?;
                d.set_item(
                    "parents",
                    c.parents
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>(),
                )?;
                d.set_item("committer", c.committer)?;
                d.set_item("author", c.author)?;
                d.set_item("time_ms", c.time_ms)?;
                d.set_item("metadata", c.metadata)?;
                Ok(d)
            })
            .collect()
    }

    /// Delete unreferenced data objects and staging tokens older than
    /// `grace_seconds`. A dry run (the default) only reports. Returns a dict report.
    #[pyo3(signature = (*, grace_seconds = 86_400.0, dry_run = true))]
    fn gc<'py>(
        &self,
        py: Python<'py>,
        grace_seconds: f64,
        dry_run: bool,
    ) -> PyResult<Bound<'py, PyDict>> {
        let grace = std::time::Duration::try_from_secs_f64(grace_seconds)
            .map_err(|e| invalid_argument(e.to_string()))?;
        let r = block(py, self.inner.gc(core::GcOptions { grace, dry_run }))?;
        let d = PyDict::new(py);
        d.set_item("dry_run", r.dry_run)?;
        d.set_item("roots", r.roots)?;
        d.set_item("commits", r.commits)?;
        d.set_item("live_data", r.live_data)?;
        d.set_item("data_deleted", r.data_deleted)?;
        d.set_item("data_bytes_deleted", r.data_bytes_deleted)?;
        d.set_item("data_kept_young", r.data_kept_young)?;
        d.set_item("tokens_deleted", r.tokens_deleted)?;
        d.set_item("records_deleted", r.records_deleted)?;
        d.set_item("commits_retired", r.commits_retired)?;
        Ok(d)
    }

    /// Check integrity: refs, commits, tree nodes, uncommitted records and
    /// data (read-only). `verify_data="all"` also re-hashes every data
    /// object; `sample=0.01` re-hashes a random 1%. Returns a dict report;
    /// `report["problems"]` is empty when all is well.
    #[pyo3(signature = (*, verify_data = "none", sample = None))]
    fn fsck<'py>(
        &self,
        py: Python<'py>,
        verify_data: &str,
        sample: Option<f64>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let verify_data = match (verify_data, sample) {
            ("none", None) => core::DataCheck::None,
            ("all", None) => core::DataCheck::All,
            ("none", Some(rate)) if (0.0..=1.0).contains(&rate) => core::DataCheck::Sample(rate),
            _ => {
                return Err(invalid_argument(
                    "verify_data is \"none\" or \"all\"; sample is a rate between 0 and 1 (without \"all\")",
                ));
            }
        };
        let r = block(py, self.inner.fsck(&core::FsckOptions { verify_data }))?;
        let d = PyDict::new(py);
        d.set_item("refs", r.refs)?;
        d.set_item("commits", r.commits)?;
        d.set_item("nodes", r.nodes)?;
        d.set_item("staged_records", r.staged_records)?;
        d.set_item("data_objects", r.data_objects)?;
        d.set_item("data_verified", r.data_verified)?;
        d.set_item("rescanned", r.rescanned)?;
        let problems = r
            .problems
            .iter()
            .map(|p| {
                let d = PyDict::new(py);
                d.set_item("kind", p.kind.as_str())?;
                d.set_item("key", &p.key)?;
                d.set_item("detail", &p.detail)?;
                Ok(d)
            })
            .collect::<PyResult<Vec<_>>>()?;
        d.set_item("problems", problems)?;
        Ok(d)
    }

    /// Check the commit signatures in the history of `reference` (ADR 0009)
    /// against the keys the server (or this repository) trusts. Returns a
    /// dict report; `report["problems"]` is empty when all is well.
    #[pyo3(signature = (reference = None))]
    fn verify_signatures<'py>(
        &self,
        py: Python<'py>,
        reference: Option<&str>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let reference = reference
            .unwrap_or_else(|| self.inner.default_branch())
            .to_owned();
        let r = block(py, self.inner.verify_signatures(&reference))?;
        let d = PyDict::new(py);
        d.set_item("commits", r.commits)?;
        d.set_item("signed", r.signed)?;
        d.set_item("verified", r.verified)?;
        d.set_item("trusted_keys", r.trusted_keys)?;
        let problems = r
            .problems
            .iter()
            .map(|p| {
                let d = PyDict::new(py);
                d.set_item("commit", p.commit.to_string())?;
                d.set_item("kind", p.kind)?;
                d.set_item("detail", &p.detail)?;
                Ok(d)
            })
            .collect::<PyResult<Vec<_>>>()?;
        d.set_item("problems", problems)?;
        Ok(d)
    }

    fn __repr__(&self) -> String {
        format!(
            "<ledgers.Repository {} default_branch={:?}>",
            self.location,
            self.inner.default_branch()
        )
    }
}

#[cfg(feature = "tables")]
impl Repository {
    /// `put` and `write_table`: bytes as they are, tables encoded and streamed.
    fn put_content(
        &self,
        py: Python<'_>,
        branch: &str,
        path: &str,
        content: dataframes::Content,
        opts: &core::ObjectOptions,
    ) -> PyResult<()> {
        match content {
            dataframes::Content::Bytes(b) => {
                block(py, self.inner.put(branch, path, b, opts)).map(|_| ())
            }
            dataframes::Content::Table(input) => {
                let repo = self.inner.clone();
                dataframes::run(py, async move {
                    dataframes::put_table(repo, branch, path, *input, opts).await
                })
                .map(|_| ())
            }
        }
    }
}
