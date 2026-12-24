//! Encoding a table on a blocking thread and streaming it into an upload.

use std::io::Write;
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use ledge_rs_core::{self as core, Repo};
use ledge_rs_tables::arrow::error::ArrowError;
use ledge_rs_tables::write::TableWriter;
use pyo3::prelude::*;

use super::TableInput;
use crate::content::Failed;
use crate::errors::LedgeError;
use crate::row_diff::tables_to_py;
use crate::runtime;

/// Encoded bytes are sent to the upload in pieces of about this size.
const PIECE: usize = 1024 * 1024;

/// Encoded pieces waiting for the upload (so at most `QUEUE * PIECE` bytes).
const QUEUE: usize = 4;

/// Why writing a table failed, before or apart from storage.
#[derive(Debug)]
pub(crate) enum TableError {
    /// The producer's stream failed.
    Input(ArrowError),
    /// Encoding failed.
    Encode(ledge_rs_tables::Error),
}

impl std::fmt::Display for TableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Input(e) => write!(f, "reading the table to write: {e}"),
            Self::Encode(e) => e.fmt(f),
        }
    }
}

impl TableError {
    pub(crate) fn into_py(self) -> PyErr {
        match self {
            Self::Input(_) => LedgeError::new_err(self.to_string()),
            Self::Encode(e) => tables_to_py(e),
        }
    }
}

/// Bytes written by the encoder, sent to the upload in [`PIECE`]s.
struct Pieces {
    tx: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
    buf: Vec<u8>,
}

impl Pieces {
    fn send(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let piece = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(PIECE)));
        self.tx
            .blocking_send(Ok(piece))
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))
    }
}

impl Write for Pieces {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= PIECE {
            self.send()?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Encode `input` on a blocking thread. Returns the encoded bytes as an
/// upload stream, and the encoder's result.
fn encode(
    input: TableInput,
) -> (
    core::UploadStream,
    tokio::task::JoinHandle<Result<(), TableError>>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(QUEUE);
    let encoder = runtime().spawn_blocking(move || {
        let res = encode_into(input, tx.clone());
        if let Err(e) = &res {
            // Fail the upload too, so a partial file is never stored.
            let _ = tx.blocking_send(Err(std::io::Error::other(e.to_string())));
        }
        res
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|piece| (piece, rx))
    })
    .boxed();
    (stream, encoder)
}

fn encode_into(
    input: TableInput,
    tx: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
) -> Result<(), TableError> {
    let TableInput { reader, plan, opts } = input;
    let sink = Pieces {
        tx,
        buf: Vec::with_capacity(PIECE),
    };
    let mut w = TableWriter::try_new(plan, &opts, sink).map_err(TableError::Encode)?;
    for batch in reader {
        w.write(&batch.map_err(TableError::Input)?)
            .map_err(TableError::Encode)?;
    }
    let mut sink = w.finish().map_err(TableError::Encode)?;
    sink.send()
        .map_err(|e| TableError::Encode(ledge_rs_tables::Error::Write(e.to_string())))
}

/// The upload's result, unless encoding failed: then that's the cause (the
/// upload failed because its stream did).
async fn settle<T>(
    upload: core::Result<T>,
    encoder: tokio::task::JoinHandle<Result<(), TableError>>,
) -> Result<T, Failed> {
    let encoding = encoder
        .await
        .map_err(|e| TableError::Encode(ledge_rs_tables::Error::Write(e.to_string())))?;
    match (upload, encoding) {
        (_, Err(e)) => Err(e.into()),
        (Err(e), Ok(())) => Err(Failed::Core(e)),
        (Ok(v), Ok(())) => Ok(v),
    }
}

/// Write a table to `path` on `branch` (uncommitted), streaming.
pub(crate) async fn put_table(
    repo: Arc<dyn Repo>,
    branch: &str,
    path: &str,
    input: TableInput,
    opts: &core::ObjectOptions,
) -> Result<core::Entry, Failed> {
    let (stream, encoder) = encode(input);
    let upload = repo.put_stream(branch, path, stream, opts).await;
    settle(upload, encoder).await
}

/// Upload a table as a data object (for `commit_files`), streaming.
pub(crate) async fn upload_table(
    repo: Arc<dyn Repo>,
    input: TableInput,
) -> Result<core::Entry, Failed> {
    let (stream, encoder) = encode(input);
    let upload = repo
        .upload_stream(stream, &core::ObjectOptions::default())
        .await;
    settle(upload, encoder).await
}
