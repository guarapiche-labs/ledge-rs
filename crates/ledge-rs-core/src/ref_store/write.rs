//! Write, delete, copy, and rename operations for `RefStore`.

use std::sync::Arc;

use futures::StreamExt;
use futures::stream::{self, BoxStream};
use object_store::path::Path;
use object_store::{
    CopyMode, CopyOptions, Extensions, PutMode, PutOptions, PutPayload, PutResult, RenameOptions,
    RenameTargetMode,
};

use super::RefStore;
use super::convert::{
    attributes_to_object_options, map_error, not_found, not_supported, require_non_empty,
};
use crate::api::UploadStream;
use crate::repo::CopyOptions as CoreCopyOptions;

impl RefStore {
    pub(super) async fn put_opts_impl(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.ensure_writable("put")?;
        let path = require_non_empty(location)?;
        match opts.mode {
            PutMode::Overwrite => {}
            PutMode::Create => return Err(not_supported("put with PutMode::Create")),
            PutMode::Update(_) => return Err(not_supported("put with PutMode::Update")),
        }
        let obj_opts = attributes_to_object_options(&opts.attributes)?;

        let entry = if payload.as_ref().len() <= 1 {
            let bytes = payload.into_iter().next().unwrap_or_default();
            self.repo
                .put(&self.reference, path, bytes, &obj_opts)
                .await
                .map_err(|e| map_error(e, location))?
        } else {
            let body: UploadStream = stream::iter(payload.into_iter().map(Ok)).boxed();
            self.repo
                .put_stream(&self.reference, path, body, &obj_opts)
                .await
                .map_err(|e| map_error(e, location))?
        };

        Ok(PutResult {
            e_tag: (!entry.checksum.is_empty()).then_some(entry.checksum),
            version: None,
            extensions: Extensions::default(),
        })
    }

    pub(super) fn delete_stream_impl(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        if !self.is_writable() {
            let msg = format!("delete on read-only {self}");
            return locations.map(move |_| Err(not_supported(&msg))).boxed();
        }
        let repo = Arc::clone(&self.repo);
        let branch = self.reference.clone();
        locations
            .then(move |res| {
                let repo = Arc::clone(&repo);
                let branch = branch.clone();
                async move {
                    let loc = res?;
                    let path = require_non_empty(&loc)?;
                    repo.delete(&branch, path)
                        .await
                        .map_err(|e| map_error(e, &loc))?;
                    Ok(loc)
                }
            })
            .boxed()
    }

    pub(super) async fn copy_opts_impl(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.ensure_writable("copy")?;
        let src = require_non_empty(from)?;
        let dst = require_non_empty(to)?;
        match options.mode {
            CopyMode::Overwrite => {}
            CopyMode::Create => return Err(not_supported("copy with CopyMode::Create")),
        }
        if src == dst {
            let _entry = self
                .repo
                .stat(&self.reference, src)
                .await
                .map_err(|e| map_error(e, from))?
                .ok_or_else(|| not_found(from))?;
            return Ok(());
        }
        self.repo
            .copy(
                &self.reference,
                src,
                dst,
                &CoreCopyOptions {
                    source_ref: None,
                    recursive: false,
                },
            )
            .await
            .map(|_| ())
            .map_err(|e| map_error(e, from))
    }

    pub(super) async fn rename_opts_impl(
        &self,
        from: &Path,
        to: &Path,
        options: RenameOptions,
    ) -> object_store::Result<()> {
        self.ensure_writable("rename")?;
        let src = require_non_empty(from)?;
        let dst = require_non_empty(to)?;
        match options.target_mode {
            RenameTargetMode::Overwrite => {}
            RenameTargetMode::Create => {
                return Err(not_supported("rename with RenameTargetMode::Create"));
            }
        }
        if src == dst {
            let _entry = self
                .repo
                .stat(&self.reference, src)
                .await
                .map_err(|e| map_error(e, from))?
                .ok_or_else(|| not_found(from))?;
            return Ok(());
        }
        self.repo
            .rename(&self.reference, src, dst, false)
            .await
            .map(|_| ())
            .map_err(|e| map_error(e, from))
    }
}
