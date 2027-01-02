//! `ledgers.Catalog`: a set of repositories under one storage root, or on one
//! server.

use std::sync::Arc;

use ledge_rs_client::Client;
use ledge_rs_core as core;
use object_store::ObjectStore;
use object_store::memory::InMemory;
use pyo3::exceptions::{PyFileNotFoundError, PyKeyError};
use pyo3::prelude::*;
use pyo3::types::{PyIterator, PyList};

use crate::block;
use crate::errors::LedgeError;
use crate::repository::{EmbeddedDirect, RepoBackend, Repository};
use crate::stores::{azure_store, client, s3_store};

enum CatalogInner {
    Embedded {
        catalog: Arc<core::Catalog>,
        direct: EmbeddedDirect,
    },
    Remote(Client),
}

/// Many repositories under one storage root (`<root>/repos/<name>/`), or on
/// one ledge-server. Use one repository per layer or domain, e.g. `bronze`,
/// `silver` and `gold`.
///
/// The embedded layout is the one ledge-server uses, so
/// `ledge-server --storage <dir>` can serve a catalog created here.
#[pyclass(frozen, module = "ledgers")]
pub(crate) struct Catalog {
    inner: CatalogInner,
    pub(crate) location: String,
}

impl Catalog {
    fn embedded(
        store: Arc<dyn ObjectStore>,
        root: &str,
        committer: &str,
        location: String,
        direct: EmbeddedDirect,
    ) -> Self {
        Self {
            inner: CatalogInner::Embedded {
                catalog: Arc::new(core::Catalog::new(store, root).with_committer(committer)),
                direct,
            },
            location,
        }
    }
}

#[pymethods]
impl Catalog {
    /// A new, empty catalog held in memory (for tests and experiments).
    #[staticmethod]
    #[pyo3(signature = (*, committer = "ledgers"))]
    fn in_memory(committer: &str) -> Self {
        Self::embedded(
            Arc::new(InMemory::new()),
            "",
            committer,
            "memory".into(),
            EmbeddedDirect::InMemory,
        )
    }

    /// A catalog in a local directory (created if missing).
    #[staticmethod]
    #[pyo3(signature = (path, *, committer = "ledgers"))]
    #[allow(clippy::needless_pass_by_value)] // PyO3 extracts an owned PathBuf
    fn local(path: std::path::PathBuf, committer: &str) -> PyResult<Self> {
        let store = core::LocalStore::arc(&path).map_err(|e| LedgeError::new_err(e.to_string()))?;
        let root = std::fs::canonicalize(&path).unwrap_or(path);
        Ok(Self::embedded(
            store,
            "",
            committer,
            format!("file://{}", root.display()),
            EmbeddedDirect::Local { root },
        ))
    }

    /// A catalog in an S3 bucket under `prefix`.
    ///
    /// Unset arguments fall back to the standard `AWS_*` environment variables.
    #[staticmethod]
    #[pyo3(signature = (
        bucket, prefix = "", *, endpoint = None, region = None,
        access_key_id = None, secret_access_key = None, allow_http = false,
        committer = "ledgers"
    ))]
    #[allow(clippy::too_many_arguments)]
    fn s3(
        bucket: &str,
        prefix: &str,
        endpoint: Option<&str>,
        region: Option<&str>,
        access_key_id: Option<&str>,
        secret_access_key: Option<&str>,
        allow_http: bool,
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
        Ok(Self::embedded(
            s3.clone(),
            prefix,
            committer,
            format!("s3://{bucket}/{prefix}"),
            EmbeddedDirect::Cloud {
                signer: s3,
                plain_base: format!("s3://{bucket}"),
            },
        ))
    }

    /// A catalog in an Azure Blob Storage / ADLS Gen2 container under `prefix`.
    ///
    /// Unset arguments fall back to the standard `AZURE_*` environment
    /// variables (see `Repository.azure`).
    #[staticmethod]
    #[pyo3(signature = (
        container, prefix = "", *, account = None, access_key = None,
        use_emulator = false, committer = "ledgers"
    ))]
    fn azure(
        container: &str,
        prefix: &str,
        account: Option<&str>,
        access_key: Option<&str>,
        use_emulator: bool,
        committer: &str,
    ) -> PyResult<Self> {
        let az = azure_store(container, account, access_key, use_emulator)?;
        Ok(Self::embedded(
            az.clone(),
            prefix,
            committer,
            format!("az://{container}/{prefix}"),
            EmbeddedDirect::Cloud {
                signer: az,
                plain_base: format!("az://{container}"),
            },
        ))
    }

    /// The repositories on the ledge-server at `url` (credentials and `direct`
    /// as in `Repository.connect`).
    #[staticmethod]
    #[pyo3(signature = (url, *, token = None, token_file = None, access_key_id = None, secret = None, direct = None))]
    fn connect(
        url: &str,
        token: Option<String>,
        token_file: Option<std::path::PathBuf>,
        access_key_id: Option<String>,
        secret: Option<String>,
        direct: Option<&str>,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: CatalogInner::Remote(client(
                url,
                token,
                token_file,
                access_key_id,
                secret,
                direct,
            )?),
            location: url.to_owned(),
        })
    }

    /// Repository names, sorted.
    fn repos(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        match &self.inner {
            CatalogInner::Embedded { catalog, .. } => block(py, catalog.list()),
            CatalogInner::Remote(c) => block(py, c.list_repos()),
        }
    }

    /// Create repository `name` ([a-z0-9-], 3-63 chars).
    #[pyo3(signature = (name, *, default_branch = "main"))]
    fn create_repo(
        &self,
        py: Python<'_>,
        name: &str,
        default_branch: &str,
    ) -> PyResult<Repository> {
        let backend = match &self.inner {
            CatalogInner::Embedded { catalog, direct } => RepoBackend::Embedded {
                repo: Arc::new(block(py, catalog.create(name, default_branch))?),
                direct: direct.clone(),
            },
            CatalogInner::Remote(c) => RepoBackend::Remote {
                repo: Arc::new(block(py, c.create_repo(name, default_branch))?),
                direct_mode: c.direct_reads(),
            },
        };
        Ok(self.wrap(backend, name))
    }

    /// Open repository `name`.
    fn repo(&self, py: Python<'_>, name: &str) -> PyResult<Repository> {
        let backend = match &self.inner {
            CatalogInner::Embedded { catalog, direct } => RepoBackend::Embedded {
                repo: Arc::new(block(py, catalog.get(name))?),
                direct: direct.clone(),
            },
            CatalogInner::Remote(c) => RepoBackend::Remote {
                repo: Arc::new(block(py, c.repo(name))?),
                direct_mode: c.direct_reads(),
            },
        };
        Ok(self.wrap(backend, name))
    }

    /// Delete repository `name` and all its data. Irreversible.
    fn delete_repo(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        match &self.inner {
            CatalogInner::Embedded { catalog, .. } => block(py, catalog.delete(name)).map(|_| ()),
            CatalogInner::Remote(c) => block(py, c.delete_repo(name)),
        }
    }

    fn __contains__(&self, py: Python<'_>, name: &str) -> PyResult<bool> {
        Ok(self.repos(py)?.iter().any(|r| r == name))
    }

    /// Number of repositories.
    fn __len__(&self, py: Python<'_>) -> PyResult<usize> {
        Ok(self.repos(py)?.len())
    }

    /// Repository names, sorted.
    fn __iter__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyIterator>> {
        PyList::new(py, self.repos(py)?)?.try_iter()
    }

    /// `catalog[name]`: like `repo(name)`, but a missing repository raises
    /// `KeyError` (the mapping convention).
    fn __getitem__(&self, py: Python<'_>, name: &str) -> PyResult<Repository> {
        self.repo(py, name).map_err(|e| {
            if e.is_instance_of::<PyFileNotFoundError>(py) {
                let key = PyKeyError::new_err(name.to_owned());
                key.set_cause(py, Some(e));
                key
            } else {
                e
            }
        })
    }

    fn __repr__(&self) -> String {
        format!("<ledgers.Catalog {}>", self.location)
    }
}

impl Catalog {
    fn wrap(&self, backend: RepoBackend, name: &str) -> Repository {
        let inner: Arc<dyn core::Repo> = match &backend {
            RepoBackend::Embedded { repo, .. } => repo.clone(),
            RepoBackend::Remote { repo, .. } => repo.clone(),
        };
        Repository {
            inner,
            backend,
            location: format!("{}/{name}", self.location.trim_end_matches('/')),
        }
    }
}
