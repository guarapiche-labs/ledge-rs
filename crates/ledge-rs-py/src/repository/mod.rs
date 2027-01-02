//! `ledgers.Repository`: one repository, embedded or served by `ledge-server`.
//!
//! The Python methods are grouped by what they work on (`PyO3`'s
//! `multiple-pymethods`): constructors here, then `refs` (branches, tags,
//! protection), `objects` (files on a branch), `commits` (committing,
//! merging, undoing, history), `tables` (DataFrames and row diffs) and
//! `maintenance` (GC, fsck, signatures).

use std::sync::Arc;

use ledge_rs_client::{DirectReadMode, RemoteRepository};
use ledge_rs_core as core;
use ledge_rs_core::Repo;
use object_store::ObjectStore;
use object_store::memory::InMemory;
use object_store::signer::Signer;
use pyo3::prelude::*;

use crate::block;
use crate::errors::{LedgeError, invalid_argument};
use crate::stores::{azure_store, client, s3_store};

mod commits;
pub(crate) mod iterators;
mod locations;
mod maintenance;
mod objects;
mod refs;
pub(crate) mod run_branch;
#[cfg(feature = "tables")]
mod tables;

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

/// Direct-read metadata for an embedded repository.
#[derive(Clone)]
pub(crate) enum EmbeddedDirect {
    InMemory,
    Local {
        root: std::path::PathBuf,
    },
    Cloud {
        signer: Arc<dyn Signer>,
        plain_base: String,
    },
}

/// Concrete backend backing a Python `Repository`, retained for direct-read
/// URL resolution (`Repository.locations`, `scan_parquet`, `scan_duckdb`).
pub(crate) enum RepoBackend {
    Embedded {
        repo: Arc<core::Repository>,
        direct: EmbeddedDirect,
    },
    Remote {
        repo: Arc<RemoteRepository>,
        direct_mode: DirectReadMode,
    },
}

/// A ledge repository: Git-style branches, commits and merges over object storage.
///
/// Embedded (`in_memory`, `local`, `s3`, `azure`) or served by ledge-server (`connect`);
/// the methods are the same.
#[pyclass(frozen, module = "ledgers")]
pub(crate) struct Repository {
    pub(crate) inner: Arc<dyn Repo>,
    pub(crate) backend: RepoBackend,
    /// "embedded" or the server URL.
    pub(crate) location: String,
}

impl Repository {
    #[allow(clippy::too_many_arguments)]
    fn embedded(
        py: Python<'_>,
        store: Arc<dyn ObjectStore>,
        prefix: &str,
        create: bool,
        default_branch: &str,
        committer: &str,
        location: String,
        direct: EmbeddedDirect,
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
        let repo = Arc::new(repo);
        Ok(Self {
            inner: repo.clone(),
            backend: RepoBackend::Embedded { repo, direct },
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
            EmbeddedDirect::InMemory,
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
        let root = std::fs::canonicalize(&path).unwrap_or(path);
        let location = format!("file://{}", root.display());
        Self::embedded(
            py,
            store,
            prefix,
            create,
            default_branch,
            committer,
            location,
            EmbeddedDirect::Local { root },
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
        let s3 = s3_store(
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
            s3.clone(),
            prefix,
            create,
            default_branch,
            committer,
            location,
            EmbeddedDirect::Cloud {
                signer: s3,
                plain_base: format!("s3://{bucket}"),
            },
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
        let az = azure_store(container, account, access_key, use_emulator)?;
        let location = format!("az://{container}/{prefix}");
        Self::embedded(
            py,
            az.clone(),
            prefix,
            create,
            default_branch,
            committer,
            location,
            EmbeddedDirect::Cloud {
                signer: az,
                plain_base: format!("az://{container}"),
            },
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
    ///
    /// `direct` controls direct bucket reads (design 0028): `"auto"` (default,
    /// or `LEDGE_DIRECT_READ_MODE`), `"always"`, or `"never"`.
    #[staticmethod]
    #[pyo3(signature = (
        url, repo, *, token = None, token_file = None, access_key_id = None, secret = None,
        create = false, default_branch = "main", direct = None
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
        direct: Option<&str>,
    ) -> PyResult<Self> {
        let client = client(url, token, token_file, access_key_id, secret, direct)?;
        let direct_mode = client.direct_reads();
        let remote = if create {
            block(py, client.create_repo(repo, default_branch))?
        } else {
            block(py, client.repo(repo))?
        };
        let remote = Arc::new(remote);
        Ok(Self {
            inner: remote.clone(),
            backend: RepoBackend::Remote {
                repo: remote,
                direct_mode,
            },
            location: url.to_owned(),
        })
    }

    /// Name of the default branch.
    #[getter]
    fn default_branch(&self) -> String {
        self.inner.default_branch().to_owned()
    }

    fn __repr__(&self) -> String {
        format!(
            "<ledgers.Repository {} default_branch={:?}>",
            self.location,
            self.inner.default_branch()
        )
    }
}
