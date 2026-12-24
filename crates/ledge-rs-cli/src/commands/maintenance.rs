//! `ledge fsck` and `gc`.

use ledge_rs_core::{DataCheck, FsckOptions, GcOptions, Repo};
use serde_json::json;

use crate::Failure;
use crate::cli::Cmd;

/// Run one of this group's commands.
pub(crate) async fn run(cmd: Cmd, r: &dyn Repo, json_out: bool) -> Result<(), Failure> {
    match cmd {
        Cmd::Fsck {
            verify_data,
            sample,
        } => fsck(r, json_out, verify_data, sample).await?,
        Cmd::Gc { grace, delete } => gc(r, json_out, grace, delete).await?,
        _ => unreachable!("not a maintenance command"),
    }
    Ok(())
}

/// `ledge fsck`.
async fn fsck(
    r: &dyn Repo,
    json_out: bool,
    verify_data: bool,
    sample: Option<f64>,
) -> Result<(), Failure> {
    let verify_data = match (verify_data, sample) {
        (true, _) => DataCheck::All,
        (false, Some(rate)) if (0.0..=1.0).contains(&rate) => DataCheck::Sample(rate),
        (false, Some(_)) => {
            return Err(Failure::Other("--sample must be between 0 and 1".into()));
        }
        (false, None) => DataCheck::None,
    };
    let rep = r.fsck(&FsckOptions { verify_data }).await?;
    if json_out {
        let problems: Vec<_> = rep
            .problems
            .iter()
            .map(|p| json!({"kind": p.kind.as_str(), "key": p.key, "detail": p.detail}))
            .collect();
        outln!(
            "{}",
            json!({
                "refs": rep.refs, "commits": rep.commits, "nodes": rep.nodes,
                "staged_records": rep.staged_records, "data_objects": rep.data_objects,
                "data_verified": rep.data_verified, "rescanned": rep.rescanned,
                "problems": problems,
            })
        );
    } else {
        outln!(
            "Checked {} refs, {} commits, {} tree nodes, {} uncommitted records, {} data objects ({} re-hashed).",
            rep.refs,
            rep.commits,
            rep.nodes,
            rep.staged_records,
            rep.data_objects,
            rep.data_verified
        );
        for p in &rep.problems {
            outln!("{:<15} {}  {}", p.kind.as_str(), p.key, p.detail);
        }
        if rep.is_clean() {
            outln!("No problems found.");
        }
    }
    if !rep.is_clean() {
        return Err(Failure::Problems(rep.problems.len()));
    }
    Ok(())
}

/// `ledge gc`.
async fn gc(
    r: &dyn Repo,
    json_out: bool,
    grace: std::time::Duration,
    delete: bool,
) -> Result<(), Failure> {
    let rep = r
        .gc(GcOptions {
            grace,
            dry_run: !delete,
        })
        .await?;
    if json_out {
        outln!(
            "{}",
            json!({
                "dry_run": rep.dry_run, "roots": rep.roots, "commits": rep.commits,
                "live_data": rep.live_data, "data_deleted": rep.data_deleted,
                "data_bytes_deleted": rep.data_bytes_deleted, "data_kept_young": rep.data_kept_young,
                "tokens_deleted": rep.tokens_deleted, "records_deleted": rep.records_deleted,
                "commits_retired": rep.commits_retired,
            })
        );
    } else {
        let verb = if rep.dry_run {
            "would delete"
        } else {
            "deleted"
        };
        outln!(
            "{} commits reachable from {} refs; {} live objects.\n{verb} {} data objects ({} bytes) and {} staging tokens ({} records); kept {} unreferenced objects younger than the grace period.\n{} unreachable commits {} (they lose data, so they can no longer be used).{}",
            rep.commits,
            rep.roots,
            rep.live_data,
            rep.data_deleted,
            rep.data_bytes_deleted,
            rep.tokens_deleted,
            rep.records_deleted,
            rep.data_kept_young,
            rep.commits_retired,
            if rep.dry_run {
                "would be retired"
            } else {
                "retired"
            },
            if rep.dry_run {
                "\nDry run: pass --delete to delete."
            } else {
                ""
            }
        );
    }
    Ok(())
}
