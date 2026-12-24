//! `ledge ui`: the web UI on one repository (feature `ui`).

use std::sync::Arc;

use ledge_rs_core::{Error, Repo, RepoOptions, Repository};

use crate::Failure;
use crate::cli::Cli;
use crate::open::{signing_options, store_for};

/// The UI's view of `--repo`: a single repository, or a catalog.
#[derive(Debug)]
struct SingleRepo {
    name: String,
    repo: Arc<dyn Repo>,
}

#[async_trait::async_trait]
impl ledge_rs_ui::RepoSource for SingleRepo {
    async fn repos(&self) -> ledge_rs_core::Result<Vec<String>> {
        Ok(vec![self.name.clone()])
    }
    async fn repo(&self, name: &str) -> ledge_rs_core::Result<Arc<dyn Repo>> {
        if name == self.name {
            Ok(self.repo.clone())
        } else {
            Err(Error::NotFound(format!("repository {name}")))
        }
    }
}

pub(crate) async fn serve_ui(cli: &Cli, listen: std::net::SocketAddr) -> Result<(), Failure> {
    if cli.repo.starts_with("http://") || cli.repo.starts_with("https://") {
        return Err(Failure::Other(format!(
            "`ledge ui` reads storage directly (a path, s3:// or az://); {} is a \
             ledge-server, which serves the UI itself at /ui",
            cli.repo
        )));
    }
    let (store, prefix) = store_for(&cli.repo)?;
    let opts = RepoOptions {
        committer: cli.committer.clone(),
        ..signing_options(cli)?
    };
    let source: Arc<dyn ledge_rs_ui::RepoSource> = match Repository::open(
        store.clone(),
        &prefix,
        opts,
    )
    .await
    {
        Ok(r) => {
            let name = cli
                .repo
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|n| !n.is_empty() && *n != ".")
                .unwrap_or("repository")
                .to_owned();
            Arc::new(SingleRepo {
                name,
                repo: Arc::new(r),
            })
        }
        Err(Error::NotFound(_)) => {
            let catalog =
                ledge_rs_core::Catalog::new(store, prefix).with_committer(cli.committer.clone());
            let n = catalog.list().await?.len();
            if n == 0 {
                eprintln!(
                    "ledge: no repository at {} and no catalog (repos/<name>/) either; serving an empty catalog",
                    cli.repo
                );
            }
            Arc::new(catalog)
        }
        Err(e) => return Err(e.into()),
    };
    let app = ledge_rs_ui::mount(axum::Router::new(), "/ui", source).route(
        "/",
        axum::routing::get(|| async { axum::response::Redirect::to("/ui") }),
    );
    let listener = tokio::net::TcpListener::bind(listen).await?;
    eprintln!(
        "ledge UI for {} at http://{listen}/ui (Ctrl-C to stop)",
        cli.repo
    );
    // TCP_NODELAY, as in ledge-server (small responses otherwise stall ~40 ms)
    let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
        let _ = tcp.set_nodelay(true);
    });
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
