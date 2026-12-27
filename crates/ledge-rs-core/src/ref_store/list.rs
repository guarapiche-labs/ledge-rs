//! Listing operations for `RefStore`.

use std::sync::Arc;

use futures::stream::{self, BoxStream};
use futures::{StreamExt, TryStreamExt};
use object_store::path::Path;
use object_store::{Extensions, ListResult, ObjectMeta};

use super::RefStore;
use super::convert::{dir_prefix, entry_to_meta, map_error};

/// Entries asked for at once.
const LIST_PAGE_SIZE: usize = 1000;

impl RefStore {
    pub(super) fn list_impl(
        &self,
        prefix: Option<&Path>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.list_after(prefix, None)
    }

    pub(super) fn list_with_offset_impl(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.list_after(prefix, Some(offset.to_string()))
    }

    /// Objects under `prefix` after `after`, a page at a time (design 0023).
    fn list_after(
        &self,
        prefix: Option<&Path>,
        after: Option<String>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let repo = Arc::clone(&self.repo);
        let reference = self.reference.clone();
        let pfx = dir_prefix(prefix);
        let err_path = prefix.cloned().unwrap_or_default();
        // `Some(after)` while there may be another page.
        stream::try_unfold(Some(after), move |state| {
            let (repo, reference) = (Arc::clone(&repo), reference.clone());
            let (pfx, err_path) = (pfx.clone(), err_path.clone());
            async move {
                let Some(after) = state else { return Ok(None) };
                let page = repo
                    .list_page(&reference, &pfx, after.as_deref(), LIST_PAGE_SIZE)
                    .await
                    .map_err(|e| map_error(e, &err_path))?;
                let items: Vec<object_store::Result<ObjectMeta>> = page
                    .items
                    .into_iter()
                    .map(|(key, entry)| Ok(entry_to_meta(Path::parse(&key)?, &entry)))
                    .collect();
                Ok::<_, object_store::Error>(Some((stream::iter(items), page.next.map(Some))))
            }
        })
        .try_flatten()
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
                .list_dir(&self.reference, &pfx, after.as_deref(), LIST_PAGE_SIZE)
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
