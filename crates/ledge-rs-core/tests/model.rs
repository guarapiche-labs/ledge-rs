//! The embedded backend against a plain model (see `model_suite`).

mod model_suite;

use std::sync::Arc;

use ledge_rs_core::{RepoOptions, Repository, TreeConfig};
use object_store::memory::InMemory;

/// Small nodes, so a dozen files make trees of several levels.
const SMALL: TreeConfig = TreeConfig {
    leaf_target: 3,
    inner_target: 3,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn embedded_agrees_with_a_plain_model() {
    let runs = model_suite::seeds(60).map(|seed| {
        tokio::spawn(async move {
            let store = Arc::new(InMemory::new());
            let opts = RepoOptions::default();
            let r = Repository::create(store, "", "main", SMALL, opts)
                .await
                .unwrap();
            r.set_protected_branches(vec![]).await.unwrap();
            model_suite::run(Arc::new(r), seed, 80).await;
        })
    });
    for run in futures::future::join_all(runs).await {
        run.unwrap();
    }
}
