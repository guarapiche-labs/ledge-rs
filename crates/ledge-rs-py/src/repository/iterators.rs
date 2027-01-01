//! Lazy paginated iterators for `Repository.list_iter` and `Repository.diff_iter` (#415 / PY-13).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ledge_rs_core::{self as core, Repo};
use pyo3::prelude::*;

use super::change_kind;
use crate::errors::{LedgeError, invalid_argument, to_py};
use crate::{records, runtime};

fn validate_page_size(page_size: isize) -> PyResult<usize> {
    if page_size < 1 {
        return Err(invalid_argument("page_size must be at least 1"));
    }
    Ok(page_size.cast_unsigned())
}

fn lock_err<T>(e: &std::sync::PoisonError<T>) -> PyErr {
    LedgeError::new_err(e.to_string())
}

/// Strictly advancing cursor check; guards against stalled or regressing cursors.
fn cursor_advances(after: Option<&str>, next: Option<&str>) -> bool {
    next.is_some_and(|n| after.is_none_or(|a| n > a))
}

struct ListIterState {
    buf: VecDeque<(String, Option<core::Entry>)>,
    after: Option<String>,
    done: bool,
}

/// Lazy paginated iterator returned by `Repository.list_iter`.
///
/// Each page is fetched on demand via `Repo::list_page` (or `Repo::list_dir`
/// when `recursive=False`) with the GIL released. Concurrent `next()` calls
/// serialize page fetches via `fetch_lock` so pages are never duplicated,
/// overwritten, or dropped.
#[pyclass(frozen, module = "ledgers._ledgers")]
pub(crate) struct ListIter {
    repo: Arc<dyn Repo>,
    reference: String,
    prefix: String,
    recursive: bool,
    detail: bool,
    page_size: usize,
    state: Mutex<ListIterState>,
    fetch_lock: tokio::sync::Mutex<()>,
}

impl ListIter {
    pub(crate) fn new(
        repo: Arc<dyn Repo>,
        reference: String,
        prefix: String,
        recursive: bool,
        detail: bool,
        page_size: isize,
    ) -> PyResult<Self> {
        let page_size = validate_page_size(page_size)?;
        Ok(Self {
            repo,
            reference,
            prefix,
            recursive,
            detail,
            page_size,
            state: Mutex::new(ListIterState {
                buf: VecDeque::new(),
                after: None,
                done: false,
            }),
            fetch_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn convert<'py>(
        &self,
        py: Python<'py>,
        path: String,
        entry: Option<core::Entry>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if self.detail {
            records::list_entry(py, &path, entry)
        } else {
            Ok(path.into_pyobject(py)?.into_any())
        }
    }

    async fn fetch_next(&self) -> PyResult<Option<(String, Option<core::Entry>)>> {
        let _fetch_guard = self.fetch_lock.lock().await;
        loop {
            let after = {
                let mut g = self.state.lock().map_err(|e| lock_err(&e))?;
                if let Some(item) = g.buf.pop_front() {
                    return Ok(Some(item));
                }
                if g.done {
                    return Ok(None);
                }
                g.after.clone()
            };

            let fetched = if self.recursive {
                self.repo
                    .list_page(
                        &self.reference,
                        &self.prefix,
                        after.as_deref(),
                        self.page_size,
                    )
                    .await
                    .map(|page| {
                        let items: Vec<(String, Option<core::Entry>)> =
                            page.items.into_iter().map(|(p, e)| (p, Some(e))).collect();
                        (items, page.next)
                    })
            } else {
                self.repo
                    .list_dir(
                        &self.reference,
                        &self.prefix,
                        after.as_deref(),
                        self.page_size,
                    )
                    .await
                    .map(|page| {
                        let mut items: Vec<(String, Option<core::Entry>)> = page
                            .entries
                            .into_iter()
                            .map(|(p, e)| (p, Some(e)))
                            .chain(page.prefixes.into_iter().map(|d| (d, None)))
                            .collect();
                        items.sort_by(|a, b| a.0.cmp(&b.0));
                        (items, page.next)
                    })
            };

            let (items, next) = match fetched {
                Ok(res) => res,
                Err(e) => {
                    self.state.lock().map_err(|le| lock_err(&le))?.done = true;
                    return Err(to_py(e));
                }
            };

            let item = {
                let mut g = self.state.lock().map_err(|e| lock_err(&e))?;
                if cursor_advances(after.as_deref(), next.as_deref()) {
                    g.after = next;
                } else {
                    g.done = true;
                    g.after = None;
                }
                g.buf = items.into();
                g.buf.pop_front()
            };

            if let Some(item) = item {
                return Ok(Some(item));
            }
        }
    }
}

#[pymethods]
impl ListIter {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        // Fast path: serve buffered item or EOF without touching Tokio.
        {
            let mut g = self.state.lock().map_err(|e| lock_err(&e))?;
            if let Some((path, entry)) = g.buf.pop_front() {
                drop(g);
                return self.convert(py, path, entry).map(Some);
            }
            if g.done {
                return Ok(None);
            }
        }

        let next_item = py.detach(|| runtime().block_on(self.fetch_next()))?;
        next_item
            .map(|(path, entry)| self.convert(py, path, entry))
            .transpose()
    }

    fn __repr__(&self) -> String {
        format!(
            "ListIter(reference={:?}, prefix={:?}, recursive={}, detail={}, page_size={})",
            self.reference, self.prefix, self.recursive, self.detail, self.page_size
        )
    }
}

struct DiffIterState {
    resolved: Option<(String, String)>,
    buf: VecDeque<core::Change>,
    after: Option<String>,
    done: bool,
}

/// Lazy paginated iterator returned by `Repository.diff_iter`.
///
/// Resolves `left` and `right` once on the first page fetch so every page
/// comes from the same pair of commits, fetching each page via
/// `Repo::diff_page` with the GIL released. Concurrent `next()` calls
/// serialize page fetches via `fetch_lock`.
#[pyclass(frozen, module = "ledgers._ledgers")]
pub(crate) struct DiffIter {
    repo: Arc<dyn Repo>,
    left: String,
    right: String,
    detail: bool,
    page_size: usize,
    state: Mutex<DiffIterState>,
    fetch_lock: tokio::sync::Mutex<()>,
}

impl DiffIter {
    pub(crate) fn new(
        repo: Arc<dyn Repo>,
        left: String,
        right: String,
        detail: bool,
        page_size: isize,
    ) -> PyResult<Self> {
        let page_size = validate_page_size(page_size)?;
        Ok(Self {
            repo,
            left,
            right,
            detail,
            page_size,
            state: Mutex::new(DiffIterState {
                resolved: None,
                buf: VecDeque::new(),
                after: None,
                done: false,
            }),
            fetch_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn convert<'py>(&self, py: Python<'py>, c: core::Change) -> PyResult<Bound<'py, PyAny>> {
        if self.detail {
            records::change(py, c)
        } else {
            let k = change_kind(&c);
            Ok((c.path, k).into_pyobject(py)?.into_any())
        }
    }

    async fn fetch_next(&self) -> PyResult<Option<core::Change>> {
        let _fetch_guard = self.fetch_lock.lock().await;
        loop {
            let (resolved, after) = {
                let mut g = self.state.lock().map_err(|e| lock_err(&e))?;
                if let Some(c) = g.buf.pop_front() {
                    return Ok(Some(c));
                }
                if g.done {
                    return Ok(None);
                }
                (g.resolved.clone(), g.after.clone())
            };

            let fetched: core::Result<((String, String), core::Page<core::Change>)> = async {
                let (l, r) = if let Some(pair) = resolved {
                    pair
                } else {
                    let (l, r) = futures::try_join!(
                        self.repo.resolve(&self.left),
                        self.repo.resolve(&self.right)
                    )?;
                    (l.to_string(), r.to_string())
                };
                let page = self
                    .repo
                    .diff_page(&l, &r, after.as_deref(), self.page_size)
                    .await?;
                Ok(((l, r), page))
            }
            .await;

            let (pair, page) = match fetched {
                Ok(res) => res,
                Err(e) => {
                    self.state.lock().map_err(|le| lock_err(&le))?.done = true;
                    return Err(to_py(e));
                }
            };

            let item = {
                let mut g = self.state.lock().map_err(|e| lock_err(&e))?;
                g.resolved = Some(pair);
                if cursor_advances(after.as_deref(), page.next.as_deref()) {
                    g.after = page.next;
                } else {
                    g.done = true;
                    g.after = None;
                }
                g.buf = page.items.into();
                g.buf.pop_front()
            };

            if let Some(c) = item {
                return Ok(Some(c));
            }
        }
    }
}

#[pymethods]
impl DiffIter {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        // Fast path: serve buffered item or EOF without touching Tokio.
        {
            let mut g = self.state.lock().map_err(|e| lock_err(&e))?;
            if let Some(c) = g.buf.pop_front() {
                drop(g);
                return self.convert(py, c).map(Some);
            }
            if g.done {
                return Ok(None);
            }
        }

        let next_item = py.detach(|| runtime().block_on(self.fetch_next()))?;
        next_item.map(|c| self.convert(py, c)).transpose()
    }

    fn __repr__(&self) -> String {
        format!(
            "DiffIter(left={:?}, right={:?}, detail={}, page_size={})",
            self.left, self.right, self.detail, self.page_size
        )
    }
}
