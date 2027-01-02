//! Constructors for the immutable `dict`-subclass records in `ledgers._records` (#195 / PY-05).
//!
//! Because each record subclasses `dict` in Python, `pandas.DataFrame(repo.log(...))`,
//! `polars.DataFrame(...)`, `json.dumps(...)`, `pickle`, `{**rec}`, and dict
//! subscripting all work natively alongside typed attributes and UTC `datetime`
//! properties (`mtime`, `committed_at`).

use ledge_rs_core as core;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyList};

struct RecordConstructors {
    object_stat: Py<PyAny>,
    list_entry: Py<PyAny>,
    change: Py<PyAny>,
    commit_info: Py<PyAny>,
    gc_report: Py<PyAny>,
    fsck_problem: Py<PyAny>,
    fsck_report: Py<PyAny>,
    signature_problem: Py<PyAny>,
    signature_report: Py<PyAny>,
    located_file: Py<PyAny>,
    locations: Py<PyAny>,
}

static RECORDS: PyOnceLock<RecordConstructors> = PyOnceLock::new();

fn constructors(py: Python<'_>) -> PyResult<&'static RecordConstructors> {
    RECORDS.get_or_try_init(py, || {
        let m = py.import("ledgers._records")?;
        let get = |name: &str| -> PyResult<Py<PyAny>> {
            Ok(m.getattr(name)?.getattr("_from_dict")?.unbind())
        };
        Ok(RecordConstructors {
            object_stat: get("ObjectStat")?,
            list_entry: get("ListEntry")?,
            change: get("Change")?,
            commit_info: get("CommitInfo")?,
            gc_report: get("GcReport")?,
            fsck_problem: get("FsckProblem")?,
            fsck_report: get("FsckReport")?,
            signature_problem: get("SignatureProblem")?,
            signature_report: get("SignatureReport")?,
            located_file: get("LocatedFile")?,
            locations: get("Locations")?,
        })
    })
}

pub(crate) fn object_stat<'py>(
    py: Python<'py>,
    path: &str,
    e: core::Entry,
) -> PyResult<Bound<'py, PyAny>> {
    let d = PyDict::new(py);
    d.set_item("path", path)?;
    d.set_item("size", e.size)?;
    d.set_item("checksum", e.checksum)?;
    d.set_item("content_type", e.content_type)?;
    d.set_item("mtime_ms", e.mtime_ms)?;
    d.set_item("metadata", e.metadata)?;
    d.set_item("address", e.address)?;
    constructors(py)?.object_stat.bind(py).call1((d,))
}

pub(crate) fn list_entry<'py>(
    py: Python<'py>,
    path: &str,
    entry: Option<core::Entry>,
) -> PyResult<Bound<'py, PyAny>> {
    let d = PyDict::new(py);
    d.set_item("path", path)?;
    match entry {
        Some(e) => {
            d.set_item("type", "file")?;
            d.set_item("size", e.size)?;
            d.set_item("checksum", e.checksum)?;
            d.set_item("content_type", e.content_type)?;
            d.set_item("mtime_ms", e.mtime_ms)?;
            d.set_item("metadata", e.metadata)?;
            d.set_item("address", e.address)?;
        }
        None => d.set_item("type", "directory")?,
    }
    constructors(py)?.list_entry.bind(py).call1((d,))
}

pub(crate) fn change(py: Python<'_>, c: core::Change) -> PyResult<Bound<'_, PyAny>> {
    let kind = match (&c.left, &c.right) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        _ => "changed",
    };
    let before = c.left.map(|e| object_stat(py, &c.path, e)).transpose()?;
    let after = c.right.map(|e| object_stat(py, &c.path, e)).transpose()?;
    let d = PyDict::new(py);
    d.set_item("path", c.path)?;
    d.set_item("kind", kind)?;
    d.set_item("before", before)?;
    d.set_item("after", after)?;
    constructors(py)?.change.bind(py).call1((d,))
}

pub(crate) fn commit_info(
    py: Python<'_>,
    id: core::CommitId,
    c: core::Commit,
) -> PyResult<Bound<'_, PyAny>> {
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
    constructors(py)?.commit_info.bind(py).call1((d,))
}

pub(crate) fn gc_report<'py>(py: Python<'py>, r: &core::GcReport) -> PyResult<Bound<'py, PyAny>> {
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
    constructors(py)?.gc_report.bind(py).call1((d,))
}

pub(crate) fn fsck_report(py: Python<'_>, r: core::FsckReport) -> PyResult<Bound<'_, PyAny>> {
    let ctors = constructors(py)?;
    let problems = PyList::empty(py);
    for p in r.problems {
        let pd = PyDict::new(py);
        pd.set_item("kind", p.kind.as_str())?;
        pd.set_item("key", p.key)?;
        pd.set_item("detail", p.detail)?;
        problems.append(ctors.fsck_problem.bind(py).call1((pd,))?)?;
    }
    let d = PyDict::new(py);
    d.set_item("refs", r.refs)?;
    d.set_item("commits", r.commits)?;
    d.set_item("nodes", r.nodes)?;
    d.set_item("staged_records", r.staged_records)?;
    d.set_item("data_objects", r.data_objects)?;
    d.set_item("data_verified", r.data_verified)?;
    d.set_item("rescanned", r.rescanned)?;
    d.set_item("problems", problems)?;
    ctors.fsck_report.bind(py).call1((d,))
}

pub(crate) fn signature_report(
    py: Python<'_>,
    r: core::SignatureReport,
) -> PyResult<Bound<'_, PyAny>> {
    let ctors = constructors(py)?;
    let problems = PyList::empty(py);
    for p in r.problems {
        let pd = PyDict::new(py);
        pd.set_item("commit", p.commit.to_string())?;
        pd.set_item("kind", p.kind)?;
        pd.set_item("detail", p.detail)?;
        problems.append(ctors.signature_problem.bind(py).call1((pd,))?)?;
    }
    let d = PyDict::new(py);
    d.set_item("commits", r.commits)?;
    d.set_item("signed", r.signed)?;
    d.set_item("verified", r.verified)?;
    d.set_item("trusted_keys", r.trusted_keys)?;
    d.set_item("problems", problems)?;
    ctors.signature_report.bind(py).call1((d,))
}

pub(crate) struct LocatedItem {
    pub(crate) path: String,
    pub(crate) size: u64,
    pub(crate) checksum: String,
    pub(crate) url: String,
}

pub(crate) fn locations<'py>(
    py: Python<'py>,
    commit: &str,
    expires_at_ms: Option<i64>,
    files: Vec<LocatedItem>,
    missing: Vec<String>,
) -> PyResult<Bound<'py, PyAny>> {
    let ctors = constructors(py)?;
    let py_files = PyList::empty(py);
    for f in files {
        let fd = PyDict::new(py);
        fd.set_item("path", f.path)?;
        fd.set_item("size", f.size)?;
        fd.set_item("checksum", f.checksum)?;
        fd.set_item("url", f.url)?;
        py_files.append(ctors.located_file.bind(py).call1((fd,))?)?;
    }
    let d = PyDict::new(py);
    d.set_item("commit", commit)?;
    d.set_item("expires_at_ms", expires_at_ms)?;
    d.set_item("files", py_files)?;
    d.set_item("missing", missing)?;
    ctors.locations.bind(py).call1((d,))
}
