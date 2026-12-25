//! Read, head, and ranged-read operations for `RefStore`.

use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use futures::stream::{self, BoxStream};
use futures::{StreamExt, TryStreamExt};
use object_store::path::Path;
use object_store::{Extensions, GetOptions, GetRange, GetResult, GetResultPayload};

use super::RefStore;
use super::convert::{
    entry_to_attributes, entry_to_meta, generic, map_error, not_found, not_supported,
    require_non_empty,
};
use crate::entry::Entry;
use crate::error::Error;
use crate::range::ByteRange;

/// Maximum in-flight range requests per `get_ranges` call.
const RANGE_CONCURRENCY: usize = 8;

fn build_get_result(
    location: &Path,
    entry: &Entry,
    range: Range<u64>,
    payload: BoxStream<'static, object_store::Result<Bytes>>,
    options: &GetOptions,
) -> object_store::Result<GetResult> {
    let meta = entry_to_meta(location.clone(), entry);
    options.check_preconditions(&meta)?;
    let attributes = entry_to_attributes(entry);
    Ok(GetResult {
        payload: GetResultPayload::Stream(payload),
        meta,
        range,
        attributes,
        extensions: Extensions::default(),
    })
}

impl RefStore {
    async fn head_result(
        &self,
        location: &Path,
        path: &str,
        options: &GetOptions,
    ) -> object_store::Result<GetResult> {
        let entry = self
            .repo
            .stat(&self.reference, path)
            .await
            .map_err(|e| map_error(e, location))?
            .ok_or_else(|| not_found(location))?;
        let meta = entry_to_meta(location.clone(), &entry);
        options.check_preconditions(&meta)?;
        let range = match &options.range {
            Some(r) => r.as_range(entry.size).map_err(generic)?,
            None => 0..entry.size,
        };
        Ok(GetResult {
            payload: GetResultPayload::Stream(stream::empty().boxed()),
            meta,
            range,
            attributes: entry_to_attributes(&entry),
            extensions: Extensions::default(),
        })
    }

    pub(super) async fn get_opts_impl(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        let path = require_non_empty(location)?;
        if options.version.is_some() {
            return Err(not_supported("versioned get"));
        }

        if options.head {
            return self.head_result(location, path, &options).await;
        }

        let loc = location.clone();
        match options.range.clone() {
            None => {
                let (entry, byte_stream) = self
                    .repo
                    .read_stream(&self.reference, path)
                    .await
                    .map_err(|e| map_error(e, location))?
                    .ok_or_else(|| not_found(location))?;
                let range = 0..entry.size;
                let mapped = byte_stream.map_err(move |e| map_error(e, &loc)).boxed();
                build_get_result(location, &entry, range, mapped, &options)
            }
            Some(GetRange::Suffix(0)) => {
                let entry = self
                    .repo
                    .stat(&self.reference, path)
                    .await
                    .map_err(|e| map_error(e, location))?
                    .ok_or_else(|| not_found(location))?;
                let range = entry.size..entry.size;
                build_get_result(location, &entry, range, stream::empty().boxed(), &options)
            }
            Some(GetRange::Suffix(n)) => {
                match self
                    .repo
                    .read_range(&self.reference, path, ByteRange::Suffix(n))
                    .await
                {
                    Ok(Some((entry, range, byte_stream))) => {
                        let mapped = byte_stream.map_err(move |e| map_error(e, &loc)).boxed();
                        build_get_result(location, &entry, range, mapped, &options)
                    }
                    Ok(None) => Err(not_found(location)),
                    Err(Error::RangeNotSatisfiable { size: 0 }) => {
                        // `object_store` treats Suffix(n) on a 0-byte object as empty 0..0.
                        let entry = self
                            .repo
                            .stat(&self.reference, path)
                            .await
                            .map_err(|e| map_error(e, location))?
                            .ok_or_else(|| not_found(location))?;
                        if entry.size != 0 {
                            return Err(map_error(
                                Error::RangeNotSatisfiable { size: 0 },
                                location,
                            ));
                        }
                        build_get_result(location, &entry, 0..0, stream::empty().boxed(), &options)
                    }
                    Err(e) => Err(map_error(e, location)),
                }
            }
            Some(GetRange::Bounded(r)) => {
                GetRange::Bounded(r.clone()).is_valid().map_err(generic)?;
                let (entry, range, byte_stream) = self
                    .repo
                    .read_range(
                        &self.reference,
                        path,
                        ByteRange::Bounded {
                            start: r.start,
                            end: r.end,
                        },
                    )
                    .await
                    .map_err(|e| map_error(e, location))?
                    .ok_or_else(|| not_found(location))?;
                let mapped = byte_stream.map_err(move |e| map_error(e, &loc)).boxed();
                build_get_result(location, &entry, range, mapped, &options)
            }
            Some(GetRange::Offset(n)) => {
                let (entry, range, byte_stream) = self
                    .repo
                    .read_range(&self.reference, path, ByteRange::From(n))
                    .await
                    .map_err(|e| map_error(e, location))?
                    .ok_or_else(|| not_found(location))?;
                let mapped = byte_stream.map_err(move |e| map_error(e, &loc)).boxed();
                build_get_result(location, &entry, range, mapped, &options)
            }
        }
    }

    pub(super) async fn get_ranges_impl(
        &self,
        location: &Path,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        let path = require_non_empty(location)?;
        if ranges.is_empty() {
            let _entry = self
                .repo
                .stat(&self.reference, path)
                .await
                .map_err(|e| map_error(e, location))?
                .ok_or_else(|| not_found(location))?;
            return Ok(Vec::new());
        }
        for r in ranges {
            GetRange::Bounded(r.clone()).is_valid().map_err(generic)?;
        }

        let repo = Arc::clone(&self.repo);
        let reference = self.reference.clone();
        let loc = location.clone();
        let owned_ranges = ranges.to_vec();

        stream::iter(owned_ranges)
            .map(move |r| {
                let repo = Arc::clone(&repo);
                let reference = reference.clone();
                let loc = loc.clone();
                async move {
                    let bytes = repo
                        .get_range(
                            &reference,
                            loc.as_ref(),
                            ByteRange::Bounded {
                                start: r.start,
                                end: r.end,
                            },
                        )
                        .await
                        .map_err(|e| map_error(e, &loc))?
                        .ok_or_else(|| not_found(&loc))?;
                    Ok(bytes)
                }
            })
            .buffered(RANGE_CONCURRENCY)
            .try_collect()
            .await
    }
}
