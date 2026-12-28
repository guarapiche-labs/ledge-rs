//! Garbage collection, integrity checks and signature verification.

use ledge_rs_core as core;
use pyo3::prelude::*;

use super::Repository;
use crate::block;
use crate::errors::invalid_argument;
use crate::records;

#[pymethods]
impl Repository {
    /// Delete unreferenced data objects and staging tokens older than
    /// `grace_seconds`. A dry run (the default) only reports. Returns a
    /// `GcReport`.
    #[pyo3(signature = (*, grace_seconds = 86_400.0, dry_run = true))]
    fn gc<'py>(
        &self,
        py: Python<'py>,
        grace_seconds: f64,
        dry_run: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let grace = std::time::Duration::try_from_secs_f64(grace_seconds)
            .map_err(|e| invalid_argument(e.to_string()))?;
        let r = block(py, self.inner.gc(core::GcOptions { grace, dry_run }))?;
        records::gc_report(py, &r)
    }

    /// Check integrity: refs, commits, tree nodes, uncommitted records and
    /// data (read-only). `verify_data="all"` also re-hashes every data
    /// object; `sample=0.01` re-hashes a random 1%. Returns an `FsckReport`;
    /// `report.problems` is empty when all is well.
    #[pyo3(signature = (*, verify_data = "none", sample = None))]
    fn fsck<'py>(
        &self,
        py: Python<'py>,
        verify_data: &str,
        sample: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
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
        records::fsck_report(py, r)
    }

    /// Check the commit signatures in the history of `reference` (ADR 0009)
    /// against the keys the server (or this repository) trusts. Returns a
    /// `SignatureReport`; `report.problems` is empty when all is well.
    #[pyo3(signature = (reference = None))]
    fn verify_signatures<'py>(
        &self,
        py: Python<'py>,
        reference: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let reference = reference
            .unwrap_or_else(|| self.inner.default_branch())
            .to_owned();
        let r = block(py, self.inner.verify_signatures(&reference))?;
        records::signature_report(py, r)
    }
}
