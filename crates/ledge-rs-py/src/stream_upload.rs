//! Constant-memory streaming uploads for `Repository.put_file`, `Repository.open_write`,
//! and `ledgers.fs.LedgeFile` (#195 / PY-04).

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::StreamExt;
use ledge_rs_core::{self as core, Repo};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyString;

use crate::content::bytes_like;
use crate::errors::{LedgeError, to_py};
use crate::runtime;

/// Chunk size read from local files and Python binary file-like objects (1 MiB).
const READ_CHUNK: usize = 1024 * 1024;

/// Bounded in-flight chunk queue for `put_file` (at most 4 MiB buffered).
const FILE_QUEUE: usize = 4;

/// Bounded in-flight chunk queue for `ObjectWriter` (with 8 MiB `fsspec` blocks,
/// at most 16 MiB buffered).
const WRITER_QUEUE: usize = 2;

struct StreamFlags {
    finished: AtomicBool,
    aborted: AtomicBool,
}

impl StreamFlags {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            finished: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
        })
    }
}

/// Turn a bounded `mpsc::Receiver` into an `UploadStream` that only signals
/// clean EOF when `flags.finished` is set; dropping or aborting before `finish`
/// always yields an I/O error so a partial file is never staged.
fn channel_stream(
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>,
    flags: Arc<StreamFlags>,
) -> core::UploadStream {
    futures::stream::unfold((rx, flags, false), |(mut rx, flags, errored)| async move {
        if errored {
            return None;
        }
        if flags.aborted.load(Ordering::Acquire) {
            return Some((
                Err(std::io::Error::other("upload aborted")),
                (rx, flags, true),
            ));
        }
        match rx.recv().await {
            Some(item) => {
                if flags.aborted.load(Ordering::Acquire) {
                    Some((
                        Err(std::io::Error::other("upload aborted")),
                        (rx, flags, true),
                    ))
                } else {
                    Some((item, (rx, flags, false)))
                }
            }
            None if flags.finished.load(Ordering::Acquire) => None,
            None => Some((
                Err(std::io::Error::other("upload aborted before finish")),
                (rx, flags, true),
            )),
        }
    })
    .boxed()
}

fn extract_chunk(obj: &Bound<'_, PyAny>) -> PyResult<Bytes> {
    if let Some(b) = bytes_like(obj) {
        return Ok(b);
    }
    if obj.is_instance_of::<pyo3::types::PyMemoryView>() {
        let b = obj.call_method0("tobytes")?;
        if let Some(bytes) = bytes_like(&b) {
            return Ok(bytes);
        }
    }
    Err(PyTypeError::new_err(format!(
        "expected a binary chunk (bytes, bytearray or memoryview), got {}",
        obj.get_type().qualname()?
    )))
}

/// Stream a local filesystem path or readable binary file-like object to
/// `branch:path` via `Repo::put_stream`.
pub(crate) fn put_file(
    py: Python<'_>,
    repo: Arc<dyn Repo>,
    branch: &str,
    path: &str,
    source: &Bound<'_, PyAny>,
    opts: core::ObjectOptions,
) -> PyResult<()> {
    if let Some(local_path) = try_pathlike(py, source)? {
        return put_local_path(py, repo, branch, path, &local_path, opts);
    }
    if source.getattr("read").is_ok_and(|f| f.is_callable()) {
        return put_file_obj(py, repo, branch, path, source, opts);
    }
    Err(PyTypeError::new_err(format!(
        "expected a file path (str or os.PathLike) or a readable binary file-like object, got {}",
        source.get_type().qualname()?
    )))
}

fn try_pathlike(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<Option<PathBuf>> {
    if obj.is_instance_of::<PyString>() {
        return Ok(Some(obj.extract::<PathBuf>()?));
    }
    if obj.hasattr("__fspath__")? {
        let fspath = py.import("os")?.getattr("fspath")?.call1((obj,))?;
        return Ok(Some(fspath.extract::<PathBuf>()?));
    }
    Ok(None)
}

fn put_local_path(
    py: Python<'_>,
    repo: Arc<dyn Repo>,
    branch: &str,
    path: &str,
    local_path: &std::path::Path,
    opts: core::ObjectOptions,
) -> PyResult<()> {
    // Open synchronously first so OS errors (FileNotFoundError, IsADirectoryError,
    // PermissionError) raise the exact standard Python exception immediately.
    let mut file = std::fs::File::open(local_path)?;
    let (tx, rx) = tokio::sync::mpsc::channel(FILE_QUEUE);
    let flags = StreamFlags::new();
    let reader_flags = Arc::clone(&flags);
    let stream = channel_stream(rx, flags);

    let branch = branch.to_owned();
    let path = path.to_owned();
    py.detach(|| {
        runtime().block_on(async move {
            let reader = runtime().spawn_blocking(move || -> std::io::Result<()> {
                let mut buf = vec![0u8; READ_CHUNK];
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        reader_flags.finished.store(true, Ordering::Release);
                        return Ok(());
                    }
                    let chunk = Bytes::copy_from_slice(&buf[..n]);
                    if tx.blocking_send(Ok(chunk)).is_err() {
                        // Upload task terminated early; its error will be returned below.
                        return Ok(());
                    }
                }
            });
            let upload = repo.put_stream(&branch, &path, stream, &opts).await;
            let read_res = reader.await;
            match read_res {
                Ok(Err(io_err)) => Err(PyErr::from(io_err)),
                Err(join_err) => Err(LedgeError::new_err(join_err.to_string())),
                Ok(Ok(())) => upload.map(|_| ()).map_err(to_py),
            }
        })
    })
}

fn put_file_obj(
    py: Python<'_>,
    repo: Arc<dyn Repo>,
    branch: &str,
    path: &str,
    source: &Bound<'_, PyAny>,
    opts: core::ObjectOptions,
) -> PyResult<()> {
    let (tx, rx) = tokio::sync::mpsc::channel(FILE_QUEUE);
    let flags = StreamFlags::new();
    let stream = channel_stream(rx, Arc::clone(&flags));

    let branch = branch.to_owned();
    let path = path.to_owned();
    let handle =
        runtime().spawn(async move { repo.put_stream(&branch, &path, stream, &opts).await });

    let mut read_err: Option<PyErr> = None;
    loop {
        let chunk_obj = match source.call_method1("read", (READ_CHUNK,)) {
            Ok(obj) => obj,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        };
        let chunk = match extract_chunk(&chunk_obj) {
            Ok(b) => b,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        };
        if chunk.is_empty() {
            flags.finished.store(true, Ordering::Release);
            break;
        }
        let sent = py.detach(|| tx.blocking_send(Ok(chunk)));
        if sent.is_err() {
            break;
        }
    }

    if read_err.is_some() {
        flags.aborted.store(true, Ordering::Release);
    }
    drop(tx);

    let upload_res = py.detach(|| runtime().block_on(handle));
    if let Some(err) = read_err {
        return Err(err);
    }
    match upload_res {
        Ok(Ok(_entry)) => Ok(()),
        Ok(Err(e)) => Err(to_py(e)),
        Err(join_err) => Err(LedgeError::new_err(join_err.to_string())),
    }
}

// ---- ObjectWriter ----------------------------------------------------------

struct WriterState {
    tx: Option<tokio::sync::mpsc::Sender<std::io::Result<Bytes>>>,
    handle: Option<tokio::task::JoinHandle<core::Result<core::Entry>>>,
    closed: bool,
    aborted: bool,
}

/// A chunked streaming writer for one object on a branch (`Repository.open_write`).
///
/// Chunks written via `write()` stream straight to storage through a bounded
/// queue (`Repo::put_stream`), keeping memory constant regardless of object
/// size. Call `finish()` (or use as a context manager) to stage the object;
/// `abort()` or exiting with an exception discards the upload without staging
/// a partial file.
#[pyclass(frozen, module = "ledgers")]
pub(crate) struct ObjectWriter {
    state: Mutex<WriterState>,
    flags: Arc<StreamFlags>,
}

impl ObjectWriter {
    pub(crate) fn open(
        repo: Arc<dyn Repo>,
        branch: String,
        path: String,
        opts: core::ObjectOptions,
    ) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(WRITER_QUEUE);
        let flags = StreamFlags::new();
        let stream = channel_stream(rx, Arc::clone(&flags));
        let handle =
            runtime().spawn(async move { repo.put_stream(&branch, &path, stream, &opts).await });
        Self {
            state: Mutex::new(WriterState {
                tx: Some(tx),
                handle: Some(handle),
                closed: false,
                aborted: false,
            }),
            flags,
        }
    }
}

impl Drop for ObjectWriter {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock()
            && !guard.closed
        {
            self.flags.aborted.store(true, Ordering::Release);
            guard.tx.take();
            guard.closed = true;
        }
    }
}

#[pymethods]
impl ObjectWriter {
    /// Stream one chunk of bytes into the upload. Returns the number of bytes written.
    fn write(&self, py: Python<'_>, data: &Bound<'_, PyAny>) -> PyResult<usize> {
        let chunk = extract_chunk(data)?;
        let len = chunk.len();
        let tx = {
            let guard = self
                .state
                .lock()
                .map_err(|e| LedgeError::new_err(e.to_string()))?;
            if guard.closed {
                return Err(PyValueError::new_err("write to closed ObjectWriter"));
            }
            guard.tx.clone()
        };
        if len == 0 {
            return Ok(0);
        }
        let Some(tx) = tx else {
            return Err(PyValueError::new_err("write to closed ObjectWriter"));
        };
        let sent = py.detach(|| tx.blocking_send(Ok(chunk)));
        if sent.is_err() {
            // The background upload ended early; surface its real error now.
            let handle = {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|e| LedgeError::new_err(e.to_string()))?;
                guard.tx.take();
                guard.closed = true;
                guard.handle.take()
            };
            if let Some(h) = handle {
                match py.detach(|| runtime().block_on(h)) {
                    Ok(Err(e)) => return Err(to_py(e)),
                    Err(e) => return Err(LedgeError::new_err(e.to_string())),
                    Ok(Ok(_)) => {}
                }
            }
            return Err(LedgeError::new_err("upload stream closed unexpectedly"));
        }
        Ok(len)
    }

    /// Finish the upload and stage the object on the branch.
    fn finish(&self, py: Python<'_>) -> PyResult<()> {
        let handle = {
            let mut guard = self
                .state
                .lock()
                .map_err(|e| LedgeError::new_err(e.to_string()))?;
            if guard.aborted {
                return Err(PyValueError::new_err(
                    "cannot finish an aborted ObjectWriter",
                ));
            }
            if guard.closed {
                return Ok(());
            }
            self.flags.finished.store(true, Ordering::Release);
            guard.tx.take();
            guard.closed = true;
            guard.handle.take()
        };
        let Some(handle) = handle else {
            return Ok(());
        };
        match py.detach(|| runtime().block_on(handle)) {
            Ok(Ok(_entry)) => Ok(()),
            Ok(Err(e)) => Err(to_py(e)),
            Err(join_err) => Err(LedgeError::new_err(join_err.to_string())),
        }
    }

    /// Abort the upload without staging any partial object.
    fn abort(&self, py: Python<'_>) -> PyResult<()> {
        let handle = {
            let mut guard = self
                .state
                .lock()
                .map_err(|e| LedgeError::new_err(e.to_string()))?;
            if guard.closed {
                return Ok(());
            }
            self.flags.aborted.store(true, Ordering::Release);
            guard.tx.take();
            guard.closed = true;
            guard.aborted = true;
            guard.handle.take()
        };
        if let Some(handle) = handle {
            let _ = py.detach(|| runtime().block_on(handle));
        }
        Ok(())
    }

    /// Alias for `finish()`.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        self.finish(py)
    }

    /// `True` after `finish()`, `abort()` or `close()`.
    #[getter]
    fn closed(&self) -> bool {
        self.state.lock().map_or(true, |g| g.closed)
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __exit__(
        &self,
        py: Python<'_>,
        exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        if exc_type.is_some() {
            let _ = self.abort(py);
        } else {
            self.finish(py)?;
        }
        Ok(false)
    }
}
