//! `ledge branch`, `tag`, `rev-parse` and `protect`.

use std::collections::BTreeMap;

use ledge_rs_core::Repo;
use serde_json::json;

use crate::Failure;
use crate::cli::{BranchArgs, Cmd, ProtectAction};

/// Run one of this group's commands.
pub(crate) async fn run(cmd: Cmd, r: &dyn Repo, json_out: bool) -> Result<(), Failure> {
    match cmd {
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
