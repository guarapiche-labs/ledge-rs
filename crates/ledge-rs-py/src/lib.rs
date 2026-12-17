//! Python bindings for ledge-rs, built with `PyO3` and maturin.
//!
//! The compiled module is `ledgers._ledgers`; the public Python API is
//! re-exported from `python/ledgers/__init__.py`.

use pyo3::prelude::*;

/// Native extension module.
#[pymodule]
#[pyo3(name = "_ledgers")]
fn native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", ledge_rs_core::VERSION)?;
    Ok(())
}
