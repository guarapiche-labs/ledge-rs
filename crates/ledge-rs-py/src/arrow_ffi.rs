//! The one place that imports an Arrow C stream from Python (#300).
//!
//! Producers (Polars, pandas, PyArrow, DuckDB, ...) hand out their data
//! through the Arrow `PyCapsule` interface: `obj.__arrow_c_stream__()`
//! returns a capsule named `"arrow_array_stream"` that holds a pointer to an
//! `ArrowArrayStream` C struct. arrow-rs reads it with
//! `RecordBatchStreamReader`, without copying the producer's buffers.
//!
//! Taking the struct out of the capsule needs one `unsafe` call. It is the
//! same call arrow-rs's own `pyarrow` feature makes; that feature pins a
//! different `PyO3` version than this crate, so it can't be used.

use ledge_rs_tables::arrow::ffi_stream::{FFI_ArrowArrayStream, RecordBatchStreamReader};
use pyo3::prelude::*;
use pyo3::types::PyCapsule;

use crate::errors::invalid_argument;

/// The capsule name the Arrow `PyCapsule` interface gives a C stream.
const STREAM: &std::ffi::CStr = c"arrow_array_stream";

/// Take the C stream out of a capsule from `__arrow_c_stream__()`.
///
/// The capsule is left holding a released stream, which its destructor
/// ignores, so the stream is released exactly once: by the returned reader.
pub(crate) fn import_stream(capsule: &Bound<'_, PyCapsule>) -> PyResult<RecordBatchStreamReader> {
    let ptr = capsule.pointer_checked(Some(STREAM))?;
    // SAFETY: `pointer_checked` verified the capsule's name. Under the Arrow
    // PyCapsule interface, a capsule named "arrow_array_stream" holds a valid
    // pointer to an `ArrowArrayStream`, the C struct `FFI_ArrowArrayStream`
    // mirrors (`#[repr(C)]`). `from_raw` moves the struct out and writes an
    // empty one (null `release`) in its place, so the producer's capsule
    // destructor won't release the stream a second time.
    let stream = unsafe { FFI_ArrowArrayStream::from_raw(ptr.as_ptr().cast()) };
    RecordBatchStreamReader::try_new(stream)
        .map_err(|e| invalid_argument(format!("not a valid Arrow stream: {e}")))
}
