//! Listing operations for `RefStore`.

use std::sync::Arc;

use futures::stream::{self, BoxStream};
use futures::{StreamExt, TryStreamExt};
use object_store::path::Path;
use object_store::{Extensions, ListResult, ObjectMeta};

use super::RefStore;
use super::convert::{dir_prefix, entry_to_meta, map_error};

/// Page size for [`crate::Repo::list_dir`] loops in `list_with_delimiter`.
const LIST_DIR_PAGE_SIZE: usize = 1000;

impl RefStore {
    pub(super) fn list_impl(
        &self,
        prefix: Option<&Path>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let repo = Arc::clone(&self.repo);
        let reference = self.reference.clone();
        let pfx = dir_prefix(prefix);
        let err_path = prefix.cloned().unwrap_or_default();

        stream::once(async move {
            let entries = repo
                .list(&reference, &pfx)
                .await
                .map_err(|e| map_error(e, &err_path))?;
            let items: Vec<object_store::Result<ObjectMeta>> = entries
                .into_iter()
                .map(|(key, entry)| {
                    let location = Path::parse(&key)?;
                    Ok(entry_to_meta(location, &entry))
                })
                .collect();
            Ok::<_, object_store::Error>(stream::iter(items))
        })
        .try_flatten()
        .boxed()
    }

    pub(super) fn list_with_offset_impl(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let offset = offset.clone();
        self.list_impl(prefix)
            .filter(move |res| {
                let keep = match res {
                    Ok(meta) => meta.location > offset,
                    Err(_) => true,
                };
                futures::future::ready(keep)
            })
            .boxed()
    }

    pub(super) async fn list_with_delimiter_impl(
        &self,
        prefix: Option<&Path>,
    ) -> object_store::Result<ListResult> {
        let pfx = dir_prefix(prefix);
        let err_path = prefix.cloned().unwrap_or_default();
        let mut objects = Vec::new();
        let mut common_prefixes = Vec::new();
        let mut after: Option<String> = None;

        loop {
            let page = self
                .repo
                .list_dir(&self.reference, &pfx, after.as_deref(), LIST_DIR_PAGE_SIZE)
                .await
                .map_err(|e| map_error(e, &err_path))?;

            for (key, entry) in page.entries {
                objects.push(entry_to_meta(Path::parse(&key)?, &entry));
            }
            for p in page.prefixes {
                common_prefixes.push(Path::parse(p.strip_suffix('/').unwrap_or(&p))?);
            }
            match page.next {
                Some(cursor) => after = Some(cursor),
                None => break,
            }
        }

        common_prefixes.sort();
        Ok(ListResult {
            common_prefixes,
            objects,
            extensions: Extensions::default(),
        })
    }
}
