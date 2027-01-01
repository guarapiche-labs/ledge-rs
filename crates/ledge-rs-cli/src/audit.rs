//! `ledge audit`: reading and verifying the audit log.

use ledge_rs_client::{Client, Credentials};
use serde_json::json;

use crate::Failure;
use crate::cli::{AuditAction, Cli};
use crate::open::store_for;

fn resolve_audit_server(
    cli: &Cli,
    server: Option<&str>,
    repository: Option<&str>,
) -> Option<(String, Option<String>)> {
    if let Some(s) = server {
        let inferred = repository.map(str::to_owned).or_else(|| {
            (cli.repo != "." && !cli.repo.contains('/') && !cli.repo.contains(':'))
                .then(|| cli.repo.clone())
        });
        return Some((s.trim_end_matches('/').to_owned(), inferred));
    }
    if !(cli.repo.starts_with("http://") || cli.repo.starts_with("https://")) {
        return None;
    }
    let trimmed = cli.repo.trim_end_matches('/');
    let after_scheme = trimmed.split_once("://").map_or("", |(_, rest)| rest);
    if let Some((host_and_prefix, seg)) = after_scheme.rsplit_once('/')
        && !host_and_prefix.is_empty()
        && !seg.is_empty()
    {
        let scheme = trimmed.split_once("://").map_or("http", |(s, _)| s);
        let base = format!("{scheme}://{host_and_prefix}");
        let repo = repository
            .map(str::to_owned)
            .or_else(|| Some(seg.to_owned()));
        Some((base, repo))
    } else {
        Some((trimmed.to_owned(), repository.map(str::to_owned)))
    }
}

fn print_audit_events(json_out: bool, storage_enabled: bool, events: &[serde_json::Value]) {
    if json_out {
        outln!(
            "{}",
            json!({"storage_enabled": storage_enabled, "events": events})
        );
        return;
    }
    if !storage_enabled {
        eprintln!("warning: audit storage sink is disabled on this server");
    }
    for e in events {
        let time = e["time"].as_i64().unwrap_or(0);
        let kind = e["kind"].as_str().unwrap_or("?");
        let who = e["principal"]["name"]
            .as_str()
            .or_else(|| e["committer"].as_str())
            .unwrap_or("-");
        let summary = match kind {
            "ref" => format!(
                "{} {} {} ({} -> {})",
                e["repo"].as_str().unwrap_or(""),
                e["op"].as_str().unwrap_or(""),
                e["ref"].as_str().unwrap_or(""),
                e["before"].as_str().map_or("-", |s| &s[..s.len().min(12)]),
                e["after"].as_str().map_or("-", |s| &s[..s.len().min(12)]),
            ),
            "admin" => format!(
                "{} {}",
                e["action"].as_str().unwrap_or(""),
                e["subject"].as_str().unwrap_or("-"),
            ),
            _ => format!(
                "{} {} -> {}",
                e["method"].as_str().unwrap_or(""),
                e["path"].as_str().unwrap_or(""),
                e["status"].as_u64().unwrap_or(0),
            ),
        };
        outln!("{time}\t{kind:<7}\t{who}\t{summary}");
    }
}

pub(crate) async fn audit_cmd(
    cli: &Cli,
    server: Option<&str>,
    action: &AuditAction,
) -> Result<(), Failure> {
    match action {
        AuditAction::Log {
            since,
            repository,
            kind,
            limit,
        } => {
            if let Some((base, repo_filter)) =
                resolve_audit_server(cli, server, repository.as_deref())
            {
                let client = Client::new(&base, Credentials::from_env())?;
                let v = client
                    .audit_log(
                        since.as_deref(),
                        repo_filter.as_deref(),
                        kind.as_deref(),
                        Some(*limit),
                    )
                    .await?;
                let enabled = v["storage_enabled"].as_bool().unwrap_or(true);
                let empty = Vec::new();
                let events = v["events"].as_array().unwrap_or(&empty);
                print_audit_events(cli.json, enabled, events);
            } else {
                let (store, prefix) = store_for(&cli.repo)?;
                let root = ledge_rs_core::Store::new(store, prefix);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
                let since_ms = since
                    .as_deref()
                    .map(|s| ledge_rs_core::parse_since_ms(s, now))
                    .transpose()?;
                let events = ledge_rs_core::read_audit_events(
                    &root,
                    &ledge_rs_core::AuditFilter {
                        since_ms,
                        repo: repository.clone(),
                        kind: kind.clone(),
                        limit: *limit,
                    },
                )
                .await?;
                print_audit_events(cli.json, true, &events);
            }
        }
        AuditAction::Verify {
            storage,
            integrity_key,
            integrity_key_previous,
        } => {
            let loc = storage.as_deref().unwrap_or(&cli.repo);
            if loc.starts_with("http://") || loc.starts_with("https://") {
                return Err(Failure::Other(
                    "`ledge audit verify` checks object storage directly: pass --storage (or --repo) with a bucket URL or directory".into(),
                ));
            }
            let secret = integrity_key.as_deref().ok_or_else(|| {
                Failure::Other(
                    "`ledge audit verify` needs --integrity-key or LEDGE_INTEGRITY_KEY".into(),
                )
            })?;
            let key = ledge_rs_core::AuditKey::new(secret, integrity_key_previous.as_deref())?;
            let (store, prefix) = store_for(loc)?;
            let root = ledge_rs_core::Store::new(store, prefix);
            let rep = ledge_rs_core::verify_audit_log(&root, &key).await?;
            if cli.json {
                outln!(
                    "{}",
                    serde_json::to_string(&rep).expect("AuditVerifyReport is serializable")
                );
            } else {
                outln!(
                    "Verified {} replica stream(s), {} batch(es), {} event(s).",
                    rep.streams,
                    rep.batches,
                    rep.events
                );
                for p in &rep.problems {
                    outln!("{:<20} {}  {}", p.kind, p.key, p.detail);
                }
                for n in &rep.notices {
                    outln!("notice: {:<20} {}  {}", n.kind, n.key, n.detail);
                }
                if rep.is_clean() {
                    outln!("No problems found.");
                }
            }
            if !rep.is_clean() {
                return Err(Failure::Problems(rep.problems.len()));
            }
        }
    }
    Ok(())
}
