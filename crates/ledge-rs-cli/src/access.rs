//! `ledge access`: role bindings on a ledge-server.

use ledge_rs_client::{Client, Credentials};

use crate::Failure;
use crate::cli::{AccessAction, Cli};

pub(crate) async fn access(
    cli: &Cli,
    server: Option<&str>,
    action: &AccessAction,
) -> Result<(), Failure> {
    let base = match server {
        Some(s) => s.trim_end_matches('/').to_owned(),
        None if cli.repo.starts_with("http://") || cli.repo.starts_with("https://") => {
            // Drop the last path segment, never part of the scheme or host:
            // `http://host` names no repository.
            let url = cli.repo.trim_end_matches('/');
            let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
            rest.rsplit_once('/')
                .map(|(server, _)| format!("{scheme}://{server}"))
                .ok_or_else(|| format!("expected <server URL>/<repository>, got {}", cli.repo))?
        }
        None => {
            return Err(
                "`ledge access` needs a ledge-server: pass --server or LEDGE_SERVER"
                    .to_owned()
                    .into(),
            );
        }
    };
    let client = Client::new(&base, Credentials::from_env())?;
    match action {
        AccessAction::List => {
            let v = client.list_access().await?;
            if cli.json {
                outln!("{v}");
            } else {
                for b in v.as_array().into_iter().flatten() {
                    outln!(
                        "{}\t{}\t{}:{}\t{}",
                        b["id"].as_str().unwrap_or(""),
                        b["role"].as_str().unwrap_or(""),
                        b["subject"]["kind"].as_str().unwrap_or(""),
                        b["subject"]["name"].as_str().unwrap_or(""),
                        b["scope"].as_str().unwrap_or(""),
                    );
                }
            }
        }
        AccessAction::Grant {
            role,
            subject,
            scope,
        } => {
            let (kind, name) = subject
                .split_once(':')
                .filter(|(k, n)| ["user", "group", "service"].contains(k) && !n.is_empty())
                .ok_or_else(|| {
                    format!("subject must be user:<name>, group:<name> or service:<name>, got {subject:?}")
                })?;
            let b = client.grant_access(kind, name, role, scope).await?;
            if cli.json {
                outln!("{b}");
            } else {
                outln!(
                    "granted {role} on {scope} to {subject} ({})",
                    b["id"].as_str().unwrap_or("")
                );
            }
        }
        AccessAction::Revoke { id } => {
            client.revoke_access(id).await?;
            if !cli.json {
                outln!("revoked {id}");
            }
        }
    }
    Ok(())
}
