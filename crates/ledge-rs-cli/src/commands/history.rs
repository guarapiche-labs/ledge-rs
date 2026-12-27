//! `ledge status`, `log`, `verify`, `show` and `diff`: looking at changes and history.

use futures::TryStreamExt as _;
use ledge_rs_core::Repo;
use serde_json::json;

use crate::Failure;
use crate::cli::Cmd;
#[cfg(not(feature = "tables"))]
use crate::open::not_built;
#[cfg(feature = "tables")]
use crate::output::print_row_diffs;
use crate::output::{matches_path, print_changes};

/// Run one of this group's commands.
pub(crate) async fn run(cmd: Cmd, r: &dyn Repo, json_out: bool) -> Result<(), Failure> {
    match cmd {
        Cmd::Status { branch } => print_changes(json_out, &r.uncommitted(&branch).await?),
        Cmd::Log {
            reference,
            max_count,
            oneline,
            path,
        } => log(r, json_out, &reference, max_count, oneline, path.as_deref()).await?,
        Cmd::Verify { reference } => {
            let reference = reference.unwrap_or_else(|| r.default_branch().to_owned());
            let rep = r.verify_signatures(&reference).await?;
            if json_out {
                let problems: Vec<_> = rep
                    .problems
                    .iter()
                    .map(|p| json!({"commit": p.commit.to_string(), "kind": p.kind, "detail": p.detail}))
                    .collect();
                outln!(
                    "{}",
                    json!({
                        "commits": rep.commits, "signed": rep.signed, "verified": rep.verified,
                        "trusted_keys": rep.trusted_keys, "problems": problems,
                    })
                );
            } else {
                outln!(
                    "{} commits: {} signed, {} verified with {} trusted key(s).",
                    rep.commits,
                    rep.signed,
                    rep.verified,
                    rep.trusted_keys
                );
                if rep.trusted_keys == 0 && rep.signed > 0 {
                    outln!(
                        "No trusted keys: signatures were not checked (set LEDGE_TRUSTED_KEYS_FILE)."
                    );
                }
                for p in &rep.problems {
                    outln!("{:<18} {}  {}", p.kind, p.commit, p.detail);
                }
            }
            if !rep.is_clean() {
                return Err(Failure::Problems(rep.problems.len()));
            }
        }
        Cmd::Show { reference } => {
            let id = r.resolve(&reference).await?;
            let c = r.commit_info(id).await?;
            outln!(
                "{}",
                serde_json::to_string_pretty(&json!({"id": id.to_string(), "commit": c}))
                    .expect("serializable")
            );
        }
        Cmd::Diff {
            left,
            right,
            paths,
            rows,
        } => {
            if !json_out && !rows {
                // Printed as they come, however many there are.
                let mut changes = ledge_rs_core::diff_stream(r, &left, &right);
                while let Some(c) = changes.try_next().await? {
                    if paths.is_empty() || paths.iter().any(|p| matches_path(p, &c.path)) {
                        print_changes(false, &[c]);
                    }
                }
                return Ok(());
            }
            let mut changes = r.diff(&left, &right).await?;
            if !paths.is_empty() {
                changes.retain(|c| paths.iter().any(|p| matches_path(p, &c.path)));
            }
            #[cfg(not(feature = "tables"))]
            if rows {
                return Err(not_built("`ledge diff --rows`", "tables"));
            }
            #[cfg(feature = "tables")]
            if rows {
                print_row_diffs(json_out, r, &left, &right, &changes).await?;
            } else {
                print_changes(json_out, &changes);
            }
            #[cfg(not(feature = "tables"))]
            print_changes(json_out, &changes);
        }
        _ => unreachable!("not a history command"),
    }
    Ok(())
}

/// `ledge log`: the first-parent history, or a path's.
async fn log(
    r: &dyn Repo,
    json_out: bool,
    reference: &str,
    max_count: usize,
    oneline: bool,
    path: Option<&str>,
) -> Result<(), Failure> {
    let log = match &path {
        Some(path) => r.history(reference, path, max_count).await?,
        None => r.log(reference, max_count).await?,
    };
    if json_out {
        let v: Vec<_> = log
            .iter()
            .map(|(id, c)| json!({"id": id.to_string(), "commit": c}))
            .collect();
        outln!("{}", serde_json::Value::Array(v));
    } else {
        for (id, c) in log {
            if oneline {
                outln!(
                    "{} {}",
                    &id.to_string()[..12],
                    c.message.lines().next().unwrap_or("")
                );
            } else {
                outln!("commit {id}");
                if c.parents.len() > 1 {
                    let ps: Vec<_> = c
                        .parents
                        .iter()
                        .map(|p| p.to_string()[..12].to_owned())
                        .collect();
                    outln!("Merge: {}", ps.join(" "));
                }
                let author = c.author.as_deref().unwrap_or(&c.committer);
                let signed = c.signature.as_ref().map_or(String::new(), |s| {
                    format!("Signed: {} key {}\n", s.alg, s.key)
                });
                outln!(
                    "Author: {author}\nCommit: {}\n{signed}Date:   {} (unix ms)\n",
                    c.committer,
                    c.time_ms
                );
                for line in c.message.lines() {
                    outln!("    {line}");
                }
                outln!();
            }
        }
    }
    Ok(())
}
