//! Garbage collection, integrity checks and signature verification.

use ledge_rs_core as core;
use pyo3::prelude::*;
use pyo3::types::PyDict;

use super::Repository;
use crate::block;
use crate::errors::invalid_argument;

#[pymethods]
impl Repository {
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
}
