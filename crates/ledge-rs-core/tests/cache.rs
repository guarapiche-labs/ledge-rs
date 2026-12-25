//! #148: all repositories of a catalog share one byte-bounded cache.

use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{Cache, Catalog};
use object_store::memory::InMemory;

#[tokio::test]
async fn repositories_share_one_bounded_cache() {
    let budget = 1 << 20;
    let cache = Cache::new(budget);
    let catalog = Catalog::new(Arc::new(InMemory::new()), "").with_cache(cache.clone());
    for name in ["one", "two", "three"] {
        let r = catalog.create(name, "main").await.unwrap();
        r.set_protected_branches(vec![]).await.unwrap();
        let files = (0..3000)
            .map(|i| {
                let e = r.upload(Bytes::from(format!("{name}-{i}")));
                (format!("dir/{i:05}-{}.csv", "x".repeat(40)), e)
            })
            .collect::<Vec<_>>();
        let mut changes = std::collections::BTreeMap::new();
        for (p, e) in files {
            changes.insert(p, Some(e.await.unwrap()));
        }
        r.commit_changes(
            "main",
            changes,
            ledge_rs_core::ExpectedHead::Any,
            "load",
            std::collections::BTreeMap::default(),
        )
        .await
        .unwrap();
    }
    for _ in 0..2 {
        for name in ["one", "two", "three"] {
            let r = catalog.get(name).await.unwrap();
            assert_eq!(r.list("main", "dir/").await.unwrap().len(), 3000);
            assert_eq!(r.log("main", 10).await.unwrap().len(), 2);
        }
    }
    cache.sync();
    let s = cache.stats();
    assert!(s.bytes <= budget, "{s:?}");
    assert!(s.entries > 0 && s.hits > 0 && s.misses > 0, "{s:?}");
    assert_eq!(catalog.cache().stats().max_bytes, budget);
}
