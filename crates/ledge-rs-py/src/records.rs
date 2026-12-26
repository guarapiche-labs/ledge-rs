//! Typed metadata records returned by `Repository` methods (#195 / PY-05).
//!
//! Each record is a frozen `#[pyclass]` with typed attribute access (including
//! UTC-aware `datetime.datetime` timestamps) and a read-only mapping interface
//! (`__getitem__`, `__contains__`, `__iter__`, `__len__`, `keys`, `values`,
//! `items`, `get`, `to_dict`) so existing dict-subscripting callers keep working.

use std::collections::BTreeMap;

use ledge_rs_core as core;
use pyo3::IntoPyObjectExt;
use pyo3::exceptions::PyKeyError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyList, PyTuple};

/// Cached `(datetime(1970, 1, 1, tzinfo=timezone.utc), timedelta)` for exact
/// millisecond-to-UTC-`datetime` conversion under the Python Limited API (`abi3`).
struct DatetimeHelpers {
    epoch_utc: Py<PyAny>,
    timedelta: Py<PyAny>,
}

static DATETIME: PyOnceLock<DatetimeHelpers> = PyOnceLock::new();

pub(crate) fn utc_from_millis(py: Python<'_>, ms: i64) -> PyResult<Bound<'_, PyAny>> {
    let helpers = DATETIME.get_or_try_init(py, || {
        let dt = py.import("datetime")?;
        let utc = dt.getattr("timezone")?.getattr("utc")?;
        let kwargs = PyDict::new(py);
        kwargs.set_item("tzinfo", utc)?;
        let epoch_utc = dt
            .getattr("datetime")?
            .call((1970, 1, 1), Some(&kwargs))?
            .unbind();
        let timedelta = dt.getattr("timedelta")?.unbind();
        Ok::<_, PyErr>(DatetimeHelpers {
            epoch_utc,
            timedelta,
        })
    })?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("milliseconds", ms)?;
    let delta = helpers.timedelta.bind(py).call((), Some(&kwargs))?;
    helpers.epoch_utc.bind(py).add(delta)
}

/// Shared mapping helpers (`keys`, `values`, `items`, `get`, `__iter__`,
/// `__contains__`, `__len__`, `to_dict`, `__eq__`) for a frozen record type.
macro_rules! impl_mapping {
    ($ty:ty, $keys:expr) => {
        #[pymethods]
        impl $ty {
            /// Field names of this record (for mapping unpacking such as `{**rec}` and `dict(rec)`).
            fn keys(&self) -> Vec<&'static str> {
                $keys.to_vec()
            }

            /// Field values in `keys()` order.
            fn values<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
                let out = PyList::empty(py);
                for k in $keys {
                    out.append(self.get_field(py, k)?)?;
                }
                Ok(out)
            }

            /// `(key, value)` pairs in `keys()` order.
            fn items<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
                let out = PyList::empty(py);
                for k in $keys {
                    let pair =
                        PyTuple::new(py, [k.into_bound_py_any(py)?, self.get_field(py, k)?])?;
                    out.append(pair)?;
                }
                Ok(out)
            }

            /// Return field `key`, or `default` if absent.
            #[pyo3(signature = (key, default = None))]
            fn get<'py>(
                &self,
                py: Python<'py>,
                key: &Bound<'py, PyAny>,
                default: Option<Bound<'py, PyAny>>,
            ) -> PyResult<Bound<'py, PyAny>> {
                if let Ok(k) = key.extract::<&str>()
                    && $keys.contains(&k)
                {
                    return self.get_field(py, k);
                }
                Ok(default.unwrap_or_else(|| py.None().into_bound(py)))
            }

            /// Convert this record into a plain `dict`.
            fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
                let d = PyDict::new(py);
                for k in $keys {
                    d.set_item(k, self.get_field(py, k)?)?;
                }
                Ok(d)
            }

            fn __getitem__<'py>(
                &self,
                py: Python<'py>,
                key: &Bound<'py, PyAny>,
            ) -> PyResult<Bound<'py, PyAny>> {
                match key.extract::<&str>() {
                    Ok(k) => self.get_field(py, k),
                    Err(_) => Err(PyKeyError::new_err(key.clone().unbind())),
                }
            }

            fn __contains__(&self, key: &Bound<'_, PyAny>) -> bool {
                key.extract::<&str>().is_ok_and(|k| $keys.contains(&k))
            }

            fn __len__(&self) -> usize {
                $keys.len()
            }

            fn __iter__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                PyList::new(py, $keys)?.call_method0("__iter__")
            }

            fn __eq__(&self, py: Python<'_>, other: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
                if let Ok(o) = other.extract::<PyRef<'_, Self>>() {
                    return (self == &*o).into_py_any(py);
                }
                if other.is_instance_of::<PyDict>() {
                    return self.to_dict(py)?.eq(other)?.into_py_any(py);
                }
                Ok(py.NotImplemented())
            }
        }
    };
}

// ---- ObjectStat ------------------------------------------------------------

const OBJECT_STAT_KEYS: &[&str] = &[
    "path",
    "size",
    "checksum",
    "content_type",
    "mtime_ms",
    "mtime",
    "metadata",
    "address",
];

/// An object's metadata, as returned by `stat` and inside `Change`.
///
/// `checksum` is the hex BLAKE3 of the bytes; `mtime` is when they were written
/// as a UTC-aware `datetime` (with `mtime_ms` kept as Unix milliseconds for
/// existing dict-style callers).
#[pyclass(frozen, module = "ledgers")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObjectStat {
    #[pyo3(get)]
    pub(crate) path: String,
    #[pyo3(get)]
    pub(crate) size: u64,
    #[pyo3(get)]
    pub(crate) checksum: String,
    #[pyo3(get)]
    pub(crate) content_type: Option<String>,
    #[pyo3(get)]
    pub(crate) mtime_ms: i64,
    #[pyo3(get)]
    pub(crate) metadata: BTreeMap<String, String>,
    #[pyo3(get)]
    pub(crate) address: String,
}

impl ObjectStat {
    pub(crate) fn from_entry(path: String, e: core::Entry) -> Self {
        Self {
            path,
            size: e.size,
            checksum: e.checksum,
            content_type: e.content_type,
            mtime_ms: e.mtime_ms,
            metadata: e.metadata,
            address: e.address,
        }
    }
}

impl ObjectStat {
    fn get_field<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        match key {
            "path" => self.path.as_str().into_bound_py_any(py),
            "size" => self.size.into_bound_py_any(py),
            "checksum" => self.checksum.as_str().into_bound_py_any(py),
            "content_type" => self.content_type.as_deref().into_bound_py_any(py),
            "mtime_ms" => self.mtime_ms.into_bound_py_any(py),
            "mtime" => self.mtime(py),
            "metadata" => self.metadata.clone().into_bound_py_any(py),
            "address" => self.address.as_str().into_bound_py_any(py),
            _ => Err(PyKeyError::new_err(key.to_owned())),
        }
    }
}

#[pymethods]
impl ObjectStat {
    /// When the bytes were written, as a UTC-aware `datetime`.
    #[getter]
    fn mtime<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        utc_from_millis(py, self.mtime_ms)
    }

    fn __repr__(&self) -> String {
        format!(
            "ObjectStat(path={:?}, size={}, checksum={:?})",
            self.path, self.size, self.checksum
        )
    }
}

impl_mapping!(ObjectStat, OBJECT_STAT_KEYS);

// ---- Change ----------------------------------------------------------------

const CHANGE_KEYS: &[&str] = &["path", "kind", "before", "after"];

/// One path difference, as returned by `diff(..., detail=True)` and
/// `uncommitted(..., detail=True)`.
///
/// `before` is the entry on the left/base side (`None` when `kind == "added"`);
/// `after` is the entry on the right/head side (`None` when `kind == "removed"`).
#[pyclass(frozen, module = "ledgers")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    #[pyo3(get)]
    pub(crate) path: String,
    #[pyo3(get)]
    pub(crate) kind: &'static str,
    #[pyo3(get)]
    pub(crate) before: Option<ObjectStat>,
    #[pyo3(get)]
    pub(crate) after: Option<ObjectStat>,
}

impl Change {
    pub(crate) fn from_core(c: core::Change) -> Self {
        let kind = match (&c.left, &c.right) {
            (None, Some(_)) => "added",
            (Some(_), None) => "removed",
            _ => "changed",
        };
        let path = c.path;
        let before = c.left.map(|e| ObjectStat::from_entry(path.clone(), e));
        let after = c.right.map(|e| ObjectStat::from_entry(path.clone(), e));
        Self {
            path,
            kind,
            before,
            after,
        }
    }
}

impl Change {
    fn get_field<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        match key {
            "path" => self.path.as_str().into_bound_py_any(py),
            "kind" => self.kind.into_bound_py_any(py),
            "before" => self.before.clone().into_bound_py_any(py),
            "after" => self.after.clone().into_bound_py_any(py),
            _ => Err(PyKeyError::new_err(key.to_owned())),
        }
    }
}

#[pymethods]
impl Change {
    fn __repr__(&self) -> String {
        format!("Change(path={:?}, kind={:?})", self.path, self.kind)
    }
}

impl_mapping!(Change, CHANGE_KEYS);

// ---- CommitInfo ------------------------------------------------------------

const COMMIT_INFO_KEYS: &[&str] = &[
    "id",
    "message",
    "parents",
    "committer",
    "author",
    "time_ms",
    "committed_at",
    "metadata",
];

/// One commit, as returned by `log` (also with `path=`, a file's history).
///
/// `committed_at` is a UTC-aware `datetime` (with `time_ms` kept as Unix
/// milliseconds for existing dict-style callers); `author` is set only when it
/// differs from `committer`.
#[pyclass(frozen, module = "ledgers")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommitInfo {
    #[pyo3(get)]
    pub(crate) id: String,
    #[pyo3(get)]
    pub(crate) message: String,
    #[pyo3(get)]
    pub(crate) parents: Vec<String>,
    #[pyo3(get)]
    pub(crate) committer: String,
    #[pyo3(get)]
    pub(crate) author: Option<String>,
    #[pyo3(get)]
    pub(crate) time_ms: i64,
    #[pyo3(get)]
    pub(crate) metadata: BTreeMap<String, String>,
}

impl CommitInfo {
    pub(crate) fn from_core(id: core::CommitId, c: core::Commit) -> Self {
        Self {
            id: id.to_string(),
            message: c.message,
            parents: c.parents.iter().map(ToString::to_string).collect(),
            committer: c.committer,
            author: c.author,
            time_ms: c.time_ms,
            metadata: c.metadata,
        }
    }
}

impl CommitInfo {
    fn get_field<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        match key {
            "id" => self.id.as_str().into_bound_py_any(py),
            "message" => self.message.as_str().into_bound_py_any(py),
            "parents" => self.parents.clone().into_bound_py_any(py),
            "committer" => self.committer.as_str().into_bound_py_any(py),
            "author" => self.author.as_deref().into_bound_py_any(py),
            "time_ms" => self.time_ms.into_bound_py_any(py),
            "committed_at" => self.committed_at(py),
            "metadata" => self.metadata.clone().into_bound_py_any(py),
            _ => Err(PyKeyError::new_err(key.to_owned())),
        }
    }
}

#[pymethods]
impl CommitInfo {
    /// When the commit was created, as a UTC-aware `datetime`.
    #[getter]
    fn committed_at<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        utc_from_millis(py, self.time_ms)
    }

    fn __repr__(&self) -> String {
        format!(
            "CommitInfo(id={:?}, message={:?}, committer={:?})",
            self.id, self.message, self.committer
        )
    }
}

impl_mapping!(CommitInfo, COMMIT_INFO_KEYS);

// ---- GcReport --------------------------------------------------------------

const GC_REPORT_KEYS: &[&str] = &[
    "dry_run",
    "roots",
    "commits",
    "live_data",
    "data_deleted",
    "data_bytes_deleted",
    "data_kept_young",
    "tokens_deleted",
    "records_deleted",
    "commits_retired",
];

/// The result of `gc`: what was found and deleted (nothing is deleted in a dry run).
#[pyclass(frozen, module = "ledgers")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GcReport {
    #[pyo3(get)]
    pub(crate) dry_run: bool,
    #[pyo3(get)]
    pub(crate) roots: usize,
    #[pyo3(get)]
    pub(crate) commits: usize,
    #[pyo3(get)]
    pub(crate) live_data: usize,
    #[pyo3(get)]
    pub(crate) data_deleted: usize,
    #[pyo3(get)]
    pub(crate) data_bytes_deleted: u64,
    #[pyo3(get)]
    pub(crate) data_kept_young: usize,
    #[pyo3(get)]
    pub(crate) tokens_deleted: usize,
    #[pyo3(get)]
    pub(crate) records_deleted: usize,
    #[pyo3(get)]
    pub(crate) commits_retired: usize,
}

impl From<core::GcReport> for GcReport {
    fn from(r: core::GcReport) -> Self {
        Self {
            dry_run: r.dry_run,
            roots: r.roots,
            commits: r.commits,
            live_data: r.live_data,
            data_deleted: r.data_deleted,
            data_bytes_deleted: r.data_bytes_deleted,
            data_kept_young: r.data_kept_young,
            tokens_deleted: r.tokens_deleted,
            records_deleted: r.records_deleted,
            commits_retired: r.commits_retired,
        }
    }
}

impl GcReport {
    fn get_field<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        match key {
            "dry_run" => self.dry_run.into_bound_py_any(py),
            "roots" => self.roots.into_bound_py_any(py),
            "commits" => self.commits.into_bound_py_any(py),
            "live_data" => self.live_data.into_bound_py_any(py),
            "data_deleted" => self.data_deleted.into_bound_py_any(py),
            "data_bytes_deleted" => self.data_bytes_deleted.into_bound_py_any(py),
            "data_kept_young" => self.data_kept_young.into_bound_py_any(py),
            "tokens_deleted" => self.tokens_deleted.into_bound_py_any(py),
            "records_deleted" => self.records_deleted.into_bound_py_any(py),
            "commits_retired" => self.commits_retired.into_bound_py_any(py),
            _ => Err(PyKeyError::new_err(key.to_owned())),
        }
    }
}

#[pymethods]
impl GcReport {
    fn __repr__(&self) -> String {
        format!(
            "GcReport(dry_run={}, data_deleted={}, commits_retired={})",
            self.dry_run, self.data_deleted, self.commits_retired
        )
    }
}

impl_mapping!(GcReport, GC_REPORT_KEYS);

// ---- FsckProblem & FsckReport ----------------------------------------------

const FSCK_PROBLEM_KEYS: &[&str] = &["kind", "key", "detail"];

/// One problem found by `fsck`: what kind, and where.
#[pyclass(frozen, module = "ledgers")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FsckProblem {
    #[pyo3(get)]
    pub(crate) kind: String,
    #[pyo3(get)]
    pub(crate) key: String,
    #[pyo3(get)]
    pub(crate) detail: String,
}

impl FsckProblem {
    fn get_field<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        match key {
            "kind" => self.kind.as_str().into_bound_py_any(py),
            "key" => self.key.as_str().into_bound_py_any(py),
            "detail" => self.detail.as_str().into_bound_py_any(py),
            _ => Err(PyKeyError::new_err(key.to_owned())),
        }
    }
}

#[pymethods]
impl FsckProblem {
    fn __repr__(&self) -> String {
        format!(
            "FsckProblem(kind={:?}, key={:?}, detail={:?})",
            self.kind, self.key, self.detail
        )
    }
}

impl_mapping!(FsckProblem, FSCK_PROBLEM_KEYS);

const FSCK_REPORT_KEYS: &[&str] = &[
    "refs",
    "commits",
    "nodes",
    "staged_records",
    "data_objects",
    "data_verified",
    "rescanned",
    "problems",
];

/// The result of `fsck`: what was checked, and the problems found (empty when
/// the repository is healthy).
#[pyclass(frozen, module = "ledgers")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FsckReport {
    #[pyo3(get)]
    pub(crate) refs: usize,
    #[pyo3(get)]
    pub(crate) commits: usize,
    #[pyo3(get)]
    pub(crate) nodes: usize,
    #[pyo3(get)]
    pub(crate) staged_records: usize,
    #[pyo3(get)]
    pub(crate) data_objects: usize,
    #[pyo3(get)]
    pub(crate) data_verified: usize,
    #[pyo3(get)]
    pub(crate) rescanned: bool,
    #[pyo3(get)]
    pub(crate) problems: Vec<FsckProblem>,
}

impl From<core::FsckReport> for FsckReport {
    fn from(r: core::FsckReport) -> Self {
        Self {
            refs: r.refs,
            commits: r.commits,
            nodes: r.nodes,
            staged_records: r.staged_records,
            data_objects: r.data_objects,
            data_verified: r.data_verified,
            rescanned: r.rescanned,
            problems: r
                .problems
                .into_iter()
                .map(|p| FsckProblem {
                    kind: p.kind.as_str().to_owned(),
                    key: p.key,
                    detail: p.detail,
                })
                .collect(),
        }
    }
}

impl FsckReport {
    fn get_field<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        match key {
            "refs" => self.refs.into_bound_py_any(py),
            "commits" => self.commits.into_bound_py_any(py),
            "nodes" => self.nodes.into_bound_py_any(py),
            "staged_records" => self.staged_records.into_bound_py_any(py),
            "data_objects" => self.data_objects.into_bound_py_any(py),
            "data_verified" => self.data_verified.into_bound_py_any(py),
            "rescanned" => self.rescanned.into_bound_py_any(py),
            "problems" => self.problems.clone().into_bound_py_any(py),
            _ => Err(PyKeyError::new_err(key.to_owned())),
        }
    }
}

#[pymethods]
impl FsckReport {
    fn __repr__(&self) -> String {
        format!(
            "FsckReport(commits={}, data_objects={}, problems={})",
            self.commits,
            self.data_objects,
            self.problems.len()
        )
    }
}

impl_mapping!(FsckReport, FSCK_REPORT_KEYS);

// ---- SignatureProblem & SignatureReport ------------------------------------

const SIGNATURE_PROBLEM_KEYS: &[&str] = &["commit", "kind", "detail"];

/// One commit that failed `verify_signatures`, and why.
#[pyclass(frozen, module = "ledgers")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SignatureProblem {
    #[pyo3(get)]
    pub(crate) commit: String,
    #[pyo3(get)]
    pub(crate) kind: String,
    #[pyo3(get)]
    pub(crate) detail: String,
}

impl SignatureProblem {
    fn get_field<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        match key {
            "commit" => self.commit.as_str().into_bound_py_any(py),
            "kind" => self.kind.as_str().into_bound_py_any(py),
            "detail" => self.detail.as_str().into_bound_py_any(py),
            _ => Err(PyKeyError::new_err(key.to_owned())),
        }
    }
}

#[pymethods]
impl SignatureProblem {
    fn __repr__(&self) -> String {
        format!(
            "SignatureProblem(commit={:?}, kind={:?}, detail={:?})",
            self.commit, self.kind, self.detail
        )
    }
}

impl_mapping!(SignatureProblem, SIGNATURE_PROBLEM_KEYS);

const SIGNATURE_REPORT_KEYS: &[&str] =
    &["commits", "signed", "verified", "trusted_keys", "problems"];

/// The result of `verify_signatures`: how many commits were checked and signed,
/// and the problems found (ADR 0009).
#[pyclass(frozen, module = "ledgers")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SignatureReport {
    #[pyo3(get)]
    pub(crate) commits: usize,
    #[pyo3(get)]
    pub(crate) signed: usize,
    #[pyo3(get)]
    pub(crate) verified: usize,
    #[pyo3(get)]
    pub(crate) trusted_keys: usize,
    #[pyo3(get)]
    pub(crate) problems: Vec<SignatureProblem>,
}

impl From<core::SignatureReport> for SignatureReport {
    fn from(r: core::SignatureReport) -> Self {
        Self {
            commits: r.commits,
            signed: r.signed,
            verified: r.verified,
            trusted_keys: r.trusted_keys,
            problems: r
                .problems
                .into_iter()
                .map(|p| SignatureProblem {
                    commit: p.commit.to_string(),
                    kind: p.kind.to_owned(),
                    detail: p.detail,
                })
                .collect(),
        }
    }
}

impl SignatureReport {
    fn get_field<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        match key {
            "commits" => self.commits.into_bound_py_any(py),
            "signed" => self.signed.into_bound_py_any(py),
            "verified" => self.verified.into_bound_py_any(py),
            "trusted_keys" => self.trusted_keys.into_bound_py_any(py),
            "problems" => self.problems.clone().into_bound_py_any(py),
            _ => Err(PyKeyError::new_err(key.to_owned())),
        }
    }
}

#[pymethods]
impl SignatureReport {
    fn __repr__(&self) -> String {
        format!(
            "SignatureReport(commits={}, signed={}, verified={}, problems={})",
            self.commits,
            self.signed,
            self.verified,
            self.problems.len()
        )
    }
}

impl_mapping!(SignatureReport, SIGNATURE_REPORT_KEYS);
