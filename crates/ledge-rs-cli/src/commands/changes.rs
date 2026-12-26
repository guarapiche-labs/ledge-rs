//! `ledge commit`, `merge`, `reset` and `revert`: commands that move a branch.

use std::collections::BTreeMap;

use ledge_rs_core::{MergeOptions, MergeStrategy, Repo, ResetScope};
use serde_json::json;

use crate::Failure;
use crate::cli::{Cmd, StrategyArg};

/// Run one of this group's commands.
pub(crate) async fn run(
    cmd: Cmd,
    r: &dyn Repo,
    author: Option<String>,
    json_out: bool,
) -> Result<(), Failure> {
    match cmd {
        Cmd::Commit {
            branch,
            message,
            metadata,
        } => {
            let done = r
                .commit(&branch, &message, metadata.into_iter().collect(), author)
                .await?;
            let c = done.id;
            if done.combined {
                // design 0018: committed, but maybe not under this message
                eprintln!(
                    "note: your changes were committed together with another writer's, in or before {c}"
                );
            }
            outln!(
                "{}",
                if json_out {
                    json!({"commit": c.to_string(), "combined": done.combined}).to_string()
                } else {
                    c.to_string()
                }
            );
        }
        Cmd::Merge {
            source,
            dest,
            strategy,
            message,
        } => {
            let o = MergeOptions {
                strategy: match strategy {
                    StrategyArg::Fail => MergeStrategy::Fail,
                    StrategyArg::SourceWins => MergeStrategy::SourceWins,
                    StrategyArg::DestWins => MergeStrategy::DestWins,
                },
                message,
                metadata: BTreeMap::new(),
            };
            let c = r.merge(&source, &dest, &o, author).await?;
            outln!(
                "{}",
                if json_out {
                    json!({"commit": c.to_string()}).to_string()
                } else {
                    c.to_string()
                }
            );
        }
        Cmd::Reset {
            branch,
            target,
            hard,
            prefix,
            path,
        } => {
            if hard {
                let c = r
                    .reset_hard(&branch, target.as_deref().unwrap_or_default())
                    .await?;
                outln!("HEAD of {branch} is now {}", &c.to_string()[..12]);
            } else {
                let scope = match (prefix, path) {
                    (Some(p), _) => ResetScope::Prefix(p),
                    (_, Some(p)) => ResetScope::Path(p),
                    _ => ResetScope::All,
                };
                r.reset(&branch, scope).await?;
            }
        }
        Cmd::Revert {
            branch,
            reference,
            mainline,
        } => {
            let c = r.revert(&branch, &reference, mainline, author).await?;
            outln!(
                "{}",
                if json_out {
                    json!({"commit": c.to_string()}).to_string()
                } else {
                    c.to_string()
                }
            );
        }
        _ => unreachable!("not a changes command"),
    }
    Ok(())
}
