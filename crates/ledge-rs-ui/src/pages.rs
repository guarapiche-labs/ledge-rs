//! Page handlers and the shared layout.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use ledge_rs_core::{Change, Commit, CommitId, Entry, Error, Listing, Repo, glob_match as glob};
use maud::{DOCTYPE, Html, html};
use serde::Deserialize;

use crate::sql::{self, Table};
use crate::{Ui, UiResult, Viewer, diff};

type St = State<Arc<Ui>>;
type Who = Option<Extension<Viewer>>;

/// Changed files read for one compare page (#149).
const MAX_LISTED_FILES: usize = 1000;

/// Files with a full diff on one compare page; the rest are listed only.
const MAX_DIFFED_FILES: usize = 50;
/// Rows shown per table preview or row diff.
const ROWS: usize = 200;
/// Rows a query returns (file view and SQL Studio).
const RESULT_ROWS: usize = 1000;
/// Entries per directory, in the tree column and per page of the Files table.
const DIR_PAGE: usize = 200;
/// Commits searched for when a file last changed (file view, Files, SQL).
const LAST_CHANGE_DEPTH: usize = 50;
/// Versions listed next to a file.
const VERSION_ROWS: usize = 12;
/// Bytes previewed from the start of a file that isn't a table (#282).
const PREVIEW_BYTES: u64 = 64 * 1024;

// Diff bounds (#282, agreed with Gian 2026-12-23): a page of diffs costs at
// most a few seconds of CPU and a few MB of HTML, whatever the files.
/// Time one text diff may take before it approximates.
const FILE_DIFF_TIME: Duration = Duration::from_secs(2);
/// Time all diffs of one page may take; files past it are listed only.
const PAGE_DIFF_TIME: Duration = Duration::from_secs(10);
/// Lines rendered per text diff.
const FILE_DIFF_LINES: usize = 2_000;
/// Lines rendered per page of text diffs.
const PAGE_DIFF_LINES: usize = 10_000;

fn cpus() -> usize {
    std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get)
}

/// Diffs computed at once in this process. They run on blocking threads, so
/// they never hold up the async workers that serve other requests (#282).
static DIFF_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(cpus().max(2)));

/// SQL queries run at once in this process. `DataFusion` runs on the async
/// workers, so half of them at most (#282).
#[cfg(feature = "sql")]
static SQL_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new((cpus() / 2).max(1)));

/// Run `f` (a diff) on a blocking thread, at most [`DIFF_SLOTS`] at a time.
async fn diff_work<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let _slot = DIFF_SLOTS
        .acquire()
        .await
        .expect("the semaphore is never closed");
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
}

// ---- helpers -------------------------------------------------------------------

/// The repositories as the current viewer may see them.
fn src(ui: &Ui, who: &Who) -> Arc<dyn crate::RepoSource> {
    who.as_ref()
        .and_then(|Extension(v)| v.source.clone())
        .unwrap_or_else(|| ui.source.clone())
}

/// Percent-encode a query-string value.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn short(id: &str) -> &str {
    &id[..id.len().min(10)]
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// "5m ago" style.
fn ago(ms: i64) -> String {
    let s = (now_ms() - ms).max(0) / 1000;
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86_400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

fn size(n: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let f = n as f64;
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KiB", f / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MiB", f / 1_048_576.0),
        _ => format!("{:.1} GiB", f / 1_073_741_824.0),
    }
}

fn author(c: &Commit) -> &str {
    c.author.as_deref().unwrap_or(&c.committer)
}

mod compare;
mod files;
mod history;
mod home;
mod layout;
mod overview;
mod studio;
#[cfg(test)]
mod tests;
mod urls;
mod versions;
mod widgets;

// The handlers, for the router in lib.rs.
pub(crate) use compare::{changes, compare};
pub(crate) use files::{blob, goto, raw, tree};
pub(crate) use history::{commit, history, log};
pub(crate) use home::home;
pub(crate) use overview::repo;
pub(crate) use studio::sql;

use layout::{Nav, Page};
