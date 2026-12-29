//! `ledge branch`, `tag`, `rev-parse` and `protect`.

use std::collections::BTreeMap;

use ledge_rs_core::{Error, Repo, TombstoneKind};
use serde_json::json;

use crate::Failure;
use crate::cli::{BranchArgs, Cmd, ProtectAction};

/// `ledge branch --deleted`.
async fn deleted(r: &dyn Repo, json_out: bool) -> Result<(), Failure> {
    let deleted = r.deleted_branches().await?;
    if json_out {
        outln!("{}", json!(deleted));
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    for t in deleted {
        let hours = (t.expires_ms - now).max(0) / 3_600_000;
        outln!(
            "{}  {:<10}  {}  {}  kept {}d {}h more",
            t.id,
            t.kind.as_str(),
            &t.commit.to_string()[..12],
            t.name,
            hours / 24,
            hours % 24
        );
    }
    Ok(())
}

/// `ledge branch --restore NAME`: at the commit of its newest tombstone.
async fn restore(r: &dyn Repo, name: &str, json_out: bool) -> Result<(), Failure> {
    let last = r
        .deleted_branches()
        .await?
        .into_iter()
        .find(|t| t.kind == TombstoneKind::Delete && t.name == name)
        .ok_or_else(|| Error::NotFound(format!("deleted branch {name}")))?;
    let c = r.create_branch(name, &last.commit.to_string()).await?;
    if json_out {
        outln!("{}", json!({"branch": name, "commit": c.to_string()}));
    } else {
        outln!("Restored branch {name} at {}", &c.to_string()[..12]);
    }
    Ok(())
}

/// `ledge branch` with one of the recovery options (design 0024). Clap allows
/// only one of them at a time.
async fn recovery(args: BranchArgs, r: &dyn Repo, json_out: bool) -> Result<(), Failure> {
    if let Some(name) = args.restore {
        restore(r, &name, json_out).await
    } else if let Some(id) = args.purge {
        r.purge_deleted(&id).await?;
        outln!("Purged {id}");
        Ok(())
    } else if let Some(days) = args.recovery_window {
        r.set_recovery_window(days).await?;
        outln!("Branches deleted from now on stay recoverable for {days} days");
        Ok(())
    } else {
        deleted(r, json_out).await
    }
}

/// Run one of this group's commands.
pub(crate) async fn run(cmd: Cmd, r: &dyn Repo, json_out: bool) -> Result<(), Failure> {
    match cmd {
        Cmd::Branch(args) if args.is_recovery() => recovery(args, r, json_out).await?,
        Cmd::Branch(BranchArgs { name: None, .. }) => {
            let branches = r.branches().await?;
            if json_out {
                outln!("{}", json!(branches));
            } else {
                let default = r.default_branch();
                for b in branches {
                    outln!("{} {b}", if b == default { '*' } else { ' ' });
                }
            }
        }
        Cmd::Branch(BranchArgs {
            name: Some(name),
            delete: true,
            ..
        }) => {
            r.delete_branch(&name).await?;
            outln!("Deleted branch {name}");
        }
        Cmd::Branch(BranchArgs {
            name: Some(name),
            start,
            ..
        }) => {
            let start = start.unwrap_or_else(|| r.default_branch().to_owned());
            let c = r.create_branch(&name, &start).await?;
            if json_out {
                outln!("{}", json!({"branch": name, "commit": c.to_string()}));
            } else {
                outln!("Created branch {name} at {}", &c.to_string()[..12]);
            }
        }
        Cmd::Tag { name: None, .. } => {
            let tags = r.tags().await?;
            if json_out {
                let v: BTreeMap<_, _> = tags.into_iter().map(|(n, c)| (n, c.to_string())).collect();
                outln!("{}", json!(v));
            } else {
                for (n, _) in tags {
                    outln!("{n}");
                }
            }
        }
        Cmd::Tag {
            name: Some(name),
            reference,
        } => {
            let c = r.create_tag(&name, &reference).await?;
            outln!(
                "{}",
                if json_out {
                    json!({"tag": name, "commit": c.to_string()}).to_string()
                } else {
                    c.to_string()
                }
            );
        }
        Cmd::RevParse { reference } => outln!("{}", r.resolve(&reference).await?),
        Cmd::Protect { action } => {
            let mut patterns = r.protected_branches().await?;
            match action.unwrap_or(ProtectAction::List) {
                ProtectAction::List => {}
                ProtectAction::Add { pattern } => {
                    if !patterns.contains(&pattern) {
                        patterns.push(pattern);
                    }
                    r.set_protected_branches(patterns.clone()).await?;
                }
                ProtectAction::Remove { pattern } => {
                    patterns.retain(|p| p != &pattern);
                    r.set_protected_branches(patterns.clone()).await?;
                }
            }
            if json_out {
                outln!("{}", json!(patterns));
            } else {
                for p in patterns {
                    outln!("{p}");
                }
            }
        }
        _ => unreachable!("not a refs command"),
    }
    Ok(())
}
