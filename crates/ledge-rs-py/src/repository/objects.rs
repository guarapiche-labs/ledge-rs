//! Files on a branch: writing, reading, listing, copying, moving, deleting.

use std::collections::BTreeMap;

use ledge_rs_core as core;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyList};

use super::Repository;
use super::iterators::ListIter;
use crate::content::{self, Content};
use crate::errors::to_py;
use crate::records;
use crate::stream_upload::{self, ObjectWriter};
use crate::{block, runtime};

#[pymethods]
impl Repository {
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
        self.put_content(py, branch, path, content::content(py, path, data)?, &opts)
    }

    /// Stream a local file (`str` or `os.PathLike`) or readable binary
    /// file-like object to `path` on `branch` in constant memory (uncommitted
    /// until `commit`).
    #[pyo3(signature = (branch, path, source, *, content_type = None, metadata = None))]
    fn put_file(
        &self,
        py: Python<'_>,
        branch: &str,
        path: &str,
        source: &Bound<'_, PyAny>,
        content_type: Option<String>,
        metadata: Option<BTreeMap<String, String>>,
    ) -> PyResult<()> {
        let opts = core::ObjectOptions {
            content_type,
            metadata: metadata.unwrap_or_default(),
        };
        stream_upload::put_file(py, self.inner.clone(), branch, path, source, opts)
    }

    /// Open a chunked streaming writer (`ObjectWriter`) for `path` on `branch`
    /// (uncommitted until `commit`).
    #[pyo3(signature = (branch, path, *, content_type = None, metadata = None))]
    fn open_write(
        &self,
        branch: &str,
        path: &str,
        content_type: Option<String>,
        metadata: Option<BTreeMap<String, String>>,
    ) -> ObjectWriter {
        let opts = core::ObjectOptions {
            content_type,
            metadata: metadata.unwrap_or_default(),
        };
        ObjectWriter::open(self.inner.clone(), branch.to_owned(), path.to_owned(), opts)
    }

    /// Metadata of `path` on `reference` as an `ObjectStat`, or `None`.
    fn stat<'py>(
        &self,
        py: Python<'py>,
        reference: &str,
        path: &str,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let Some(e) = block(py, self.inner.stat(reference, path))? else {
            return Ok(None);
        };
        Ok(Some(records::object_stat(py, path, e)?))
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
    /// end in `/`). With `detail=True`, `ListEntry` records instead of paths:
    /// `path`, `type` (`"file"` or `"directory"`) and, for files, `size`,
    /// `checksum`, `content_type`, `mtime_ms`, `mtime`, `metadata` and
    /// `address`.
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
            out.append(records::list_entry(py, &path, entry)?)?;
        }
        Ok(out)
    }

    /// Lazily iterate over paths under `prefix` on `reference`, one page at a
    /// time (releasing the GIL for each page fetch).
    ///
    /// With `recursive=False`, yields only the directory `prefix`: its files
    /// and sub-directories (ending in `/`). With `detail=True`, yields
    /// `ListEntry` records instead of paths. Pages of a branch can come from
    /// different commits if it moves in between; pass `repo.resolve(branch)`
    /// to pin them.
    #[pyo3(signature = (reference, prefix = "", *, recursive = true, detail = false, page_size = 1000))]
    fn list_iter(
        &self,
        reference: &str,
        prefix: &str,
        recursive: bool,
        detail: bool,
        page_size: isize,
    ) -> PyResult<ListIter> {
        ListIter::new(
            self.inner.clone(),
            reference.to_owned(),
            prefix.to_owned(),
            recursive,
            detail,
            page_size,
        )
    }
}

impl Repository {
    /// Write bytes as they are, or a table encoded and streamed (#300).
    pub(super) fn put_content(
        &self,
        py: Python<'_>,
        branch: &str,
        path: &str,
        content: Content,
        opts: &core::ObjectOptions,
    ) -> PyResult<()> {
        let repo = self.inner.clone();
        content::run(py, content::put(repo, branch, path, content, opts)).map(|_| ())
    }
}
