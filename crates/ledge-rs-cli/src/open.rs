//! Opening the repository `--repo` names: embedded on a store, or through ledge-server.

use std::path::PathBuf;
use std::sync::Arc;

use ledge_rs_client::{Client, Credentials, DirectReadMode};
use ledge_rs_core::{Repo, RepoOptions, Repository, SigningKey, TreeConfig, TrustedKeys};
use object_store::ObjectStore;

use crate::Failure;
use crate::cli::Cli;

pub(crate) fn store_for(location: &str) -> Result<(Arc<dyn ObjectStore>, String), String> {
    ledge_rs_core::location::parse(location).map_err(|e| e.to_string())
}

/// Open (or create, for `init`) the repository named by `--repo`:
/// `http(s)://server[/prefix]/<repo>` goes through ledge-server, anything else is embedded.
pub(crate) async fn open_repo(cli: &Cli, create: Option<&str>) -> Result<Arc<dyn Repo>, Failure> {
    if cli.repo.starts_with("http://") || cli.repo.starts_with("https://") {
        let (base, name) = cli
            .repo
            .trim_end_matches('/')
            .rsplit_once('/')
            .ok_or_else(|| format!("expected <server URL>/<repository>, got {}", cli.repo))?;
        let mode: DirectReadMode = cli.direct_reads.parse()?;
        let client = Client::new(base, Credentials::from_env())?.with_direct_reads(mode);
        let r = match create {
            Some(default_branch) => client.create_repo(name, default_branch).await?,
            None => client.repo(name).await?,
        };
        return Ok(Arc::new(r));
    }
    let (store, prefix) = store_for(&cli.repo)?;
    let opts = RepoOptions {
        committer: cli.committer.clone(),
        ..signing_options(cli)?
    };
    let r = match create {
        Some(default_branch) => {
            Repository::create(store, &prefix, default_branch, TreeConfig::default(), opts).await?
        }
        None => Repository::open(store, &prefix, opts).await?,
    };
    Ok(Arc::new(r))
}

/// What a command needs that this build left out (#150).
#[cfg(any(not(feature = "ui"), not(feature = "tables")))]
pub(crate) fn not_built(what: &str, feature: &str) -> Failure {
    Failure::Other(format!(
        "{what} is not in this build of ledge: rebuild with the `{feature}` feature \
         (it is on by default; `cargo install ledge-rs-cli` includes it)"
    ))
}

/// Signing key and trusted keys for an embedded repository (ADR 0009).
pub(crate) fn signing_options(cli: &Cli) -> Result<RepoOptions, Failure> {
    let read = |what: &str, p: &PathBuf| {
        std::fs::read_to_string(p)
            .map_err(|e| Failure::Other(format!("{what} {}: {e}", p.display())))
    };
    let signer = match &cli.signing_key_file {
        Some(p) => Some(Arc::new(SigningKey::from_pem(&read("signing key", p)?)?)),
        None => None,
    };
    let trusted = match &cli.trusted_keys_file {
        Some(p) => Some(Arc::new(TrustedKeys::from_pem_bundle(&read(
            "trusted keys",
            p,
        )?)?)),
        None => None,
    };
    Ok(RepoOptions {
        signer,
        trusted,
        ..RepoOptions::default()
    })
}
