//! Ordered, abort-safe multipart upload bridge for `RefStore`.

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream;
use futures::{FutureExt, StreamExt};
use object_store::path::Path;
use object_store::{
    Extensions, MultipartUpload, PutMultipartOptions, PutPayload, PutResult, UploadPart,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::RefStore;
use super::convert::{attributes_to_object_options, generic_msg, map_error, require_non_empty};
use crate::api::UploadStream;
use crate::entry::Entry;

type PartPayload = (PutPayload, oneshot::Sender<()>);

impl RefStore {
    pub(super) fn put_multipart_opts_impl(
        &self,
        location: &Path,
        opts: &PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.ensure_writable("put_multipart")?;
        let path = require_non_empty(location)?.to_owned();
        let obj_opts = attributes_to_object_options(&opts.attributes)?;

        let (order_tx, order_rx) = mpsc::unbounded_channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let (abort_tx, abort_rx) = oneshot::channel();

        let state = UploadStreamState {
            order_rx,
            finish_rx: Some(finish_rx),
            abort_rx,
            pending: VecDeque::new(),
            current_ack: None,
        };
        let body: UploadStream = stream::try_unfold(state, next_upload_chunk).boxed();

        let repo = Arc::clone(&self.repo);
        let branch = self.reference.clone();
        let handle =
            tokio::spawn(async move { repo.put_stream(&branch, &path, body, &obj_opts).await });

        Ok(Box::new(RefStoreMultipartUpload {
            location: location.clone(),
            order_tx: Some(order_tx),
            finish_tx: Some(finish_tx),
            abort_tx: Some(abort_tx),
            handle: Some(handle),
        }))
    }
}

struct UploadStreamState {
    order_rx: mpsc::UnboundedReceiver<oneshot::Receiver<PartPayload>>,
    finish_rx: Option<oneshot::Receiver<()>>,
    abort_rx: oneshot::Receiver<()>,
    pending: VecDeque<Bytes>,
    current_ack: Option<oneshot::Sender<()>>,
}

fn aborted_err() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "multipart upload aborted")
}

async fn next_upload_chunk(
    mut state: UploadStreamState,
) -> io::Result<Option<(Bytes, UploadStreamState)>> {
    loop {
        if !matches!(
            state.abort_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            return Err(aborted_err());
        }
        if let Some(chunk) = state.pending.pop_front() {
            return Ok(Some((chunk, state)));
        }
        // Release the previous part's UploadPart future once all its chunks were yielded.
        if let Some(ack_tx) = state.current_ack.take() {
            let _ = ack_tx.send(());
        }

        let next_part = tokio::select! {
            biased;
            _ = &mut state.abort_rx => return Err(aborted_err()),
            part = state.order_rx.recv() => part,
        };

        if let Some(part_rx) = next_part {
            let (payload, ack_tx) = tokio::select! {
                biased;
                _ = &mut state.abort_rx => return Err(aborted_err()),
                res = part_rx => res.map_err(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "upload part dropped")
                })?,
            };
            state.pending.extend(payload);
            state.current_ack = Some(ack_tx);
            continue;
        }

        // Order channel closed: treat as clean EOF only if `complete()` signaled `finish_tx`.
        let Some(finish_rx) = state.finish_rx.take() else {
            return Err(aborted_err());
        };
        if finish_rx.await.is_ok() {
            return Ok(None);
        }
        return Err(aborted_err());
    }
}

#[derive(Debug)]
struct RefStoreMultipartUpload {
    location: Path,
    order_tx: Option<mpsc::UnboundedSender<oneshot::Receiver<PartPayload>>>,
    finish_tx: Option<oneshot::Sender<()>>,
    abort_tx: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<crate::Result<Entry>>>,
}

impl Drop for RefStoreMultipartUpload {
    fn drop(&mut self) {
        if self.handle.is_some()
            && let Some(abort_tx) = self.abort_tx.take()
        {
            let _ = abort_tx.send(());
        }
    }
}

#[async_trait]
impl MultipartUpload for RefStoreMultipartUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        let Some(order_tx) = &self.order_tx else {
            return futures::future::ready(Err(generic_msg("multipart upload already finished")))
                .boxed();
        };
        let (part_tx, part_rx) = oneshot::channel();
        let (ack_tx, ack_rx) = oneshot::channel();
        // Enqueue synchronously so concurrent polling (`try_join_all`) preserves part order.
        if order_tx.send(part_rx).is_err() {
            return futures::future::ready(Err(generic_msg("multipart upload stream closed")))
                .boxed();
        }
        async move {
            part_tx
                .send((data, ack_tx))
                .map_err(|_| generic_msg("multipart upload stream closed"))?;
            ack_rx
                .await
                .map_err(|_| generic_msg("multipart upload failed while streaming part"))
        }
        .boxed()
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        if let Some(finish_tx) = self.finish_tx.take() {
            let _ = finish_tx.send(());
        }
        // Dropping order_tx closes order_rx so the stream finishes after queued parts drain.
        self.order_tx.take();

        let handle = self
            .handle
            .take()
            .ok_or_else(|| generic_msg("multipart upload already finished"))?;
        let entry = handle.await?.map_err(|e| map_error(e, &self.location))?;
        self.abort_tx.take();
        Ok(PutResult {
            e_tag: (!entry.checksum.is_empty()).then_some(entry.checksum),
            version: None,
            extensions: Extensions::default(),
        })
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        // Signal abort_tx immediately so any wait on an unpolled UploadPart wakes up.
        if let Some(abort_tx) = self.abort_tx.take() {
            let _ = abort_tx.send(());
        }
        self.finish_tx.take();
        self.order_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
        Ok(())
    }
}
