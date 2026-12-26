//! `ledge`: git-style command-line interface for ledge-rs repositories.
//!
//! The repository is given by `--repo` or `LEDGE_REPO`:
//! - a local directory: `./data/lake`, `file:///srv/lake`
//! - S3: `s3://bucket/prefix`, configured with the standard `AWS_*`
//!   variables (`AWS_ENDPOINT_URL`, `AWS_REGION`, credentials, `AWS_ALLOW_HTTP`).
//! - Azure Blob Storage / ADLS Gen2: `az://container/prefix` (or `abfss://…`),
//!   configured with the standard `AZURE_*` variables.
//! - a `ledge-server`: `https://server/<repo>` (or `http://`), with the
//!   credentials in `LEDGE_TOKEN`, `LEDGE_TOKEN_FILE` or
//!   `LEDGE_ACCESS_KEY_ID` + `LEDGE_SECRET_ACCESS_KEY`.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use clap::Parser;
use ledge_rs_core::Error;
use serde_json::json;

use crate::access::access;
use crate::audit::audit_cmd;
use crate::cli::{Cli, Cmd};
#[cfg(not(feature = "ui"))]
use crate::open::not_built;
use crate::open::open_repo;
#[cfg(feature = "ui")]
use crate::ui::serve_ui;

#[macro_use]
mod output;
mod access;
mod audit;
mod cli;
mod commands;
mod open;
#[cfg(feature = "ui")]
mod ui;

fn exit_code(e: &Error) -> u8 {
    match e {
        Error::NotFound(_) => 2,
        Error::Conflict(_) | Error::HeadMoved { .. } => 3,
        Error::DestinationDirty(_) => 4,
        Error::NoChanges(_) | Error::NothingToMerge(_) => 5,
        Error::BranchProtected(_) => 6,
        // 7: an integrity check found problems (fsck, verify, audit verify).
        // 8: the commit was garbage-collected (design 0016).
        Error::CommitCollected(_) => 8,
        _ => 1,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Ledge(e)) => {
            eprintln!("ledge: {e}");
            if let Error::Conflict(paths) = &e {
                for p in paths {
                    eprintln!("  conflict: {p}");
                }
            }
            if let Error::HeadMoved { paths, .. } = &e {
                for p in paths {
                    eprintln!("  changed: {p}");
                }
            }
            ExitCode::from(exit_code(&e))
        }
        Err(Failure::Other(msg)) => {
            eprintln!("ledge: {msg}");
            ExitCode::from(1)
        }
        Err(Failure::Problems(n)) => {
            eprintln!("ledge: {n} problem(s) found");
            ExitCode::from(7)
        }
    }
}

enum Failure {
    Ledge(Error),
    Other(String),
    /// An integrity check (`fsck`, `verify`) found this many problems (exit code 7).
    Problems(usize),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Self::Ledge(e)
    }
}

impl From<String> for Failure {
    fn from(e: String) -> Self {
        Self::Other(e)
    }
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Self::Other(e.to_string())
    }
}

async fn run(cli: Cli) -> Result<(), Failure> {
    if let Cmd::Ui { listen } = &cli.cmd {
        #[cfg(feature = "ui")]
        return serve_ui(&cli, *listen).await;
        #[cfg(not(feature = "ui"))]
        {
            let _ = listen;
            return Err(not_built("`ledge ui`", "ui"));
        }
    }
    if let Cmd::Access { server, action } = &cli.cmd {
        return access(&cli, server.as_deref(), action).await;
    }
    if let Cmd::Audit { server, action } = &cli.cmd {
        return audit_cmd(&cli, server.as_deref(), action).await;
    }
    if let Cmd::Init { default_branch } = &cli.cmd {
        let r = open_repo(&cli, Some(default_branch)).await?;
        let head = r.resolve(default_branch).await?;
        if cli.json {
            outln!(
                "{}",
                json!({"default_branch": default_branch, "commit": head.to_string()})
            );
        } else {
            outln!(
                "Initialized ledge repository at {} (branch {default_branch})",
                cli.repo
            );
        }
        return Ok(());
    }
    let r = open_repo(&cli, None).await?;
    let author = cli.author.clone();
    let json_out = cli.json;
    match cli.cmd {
        Cmd::Init { .. } | Cmd::Ui { .. } | Cmd::Access { .. } | Cmd::Audit { .. } => {
            unreachable!("handled above")
        }
        cmd @ (Cmd::Branch(_) | Cmd::Tag { .. } | Cmd::RevParse { .. } | Cmd::Protect { .. }) => {
            commands::refs::run(cmd, &*r, json_out).await
        }
        cmd @ (Cmd::Put { .. }
        | Cmd::Cat { .. }
        | Cmd::Stat { .. }
        | Cmd::Ls { .. }
        | Cmd::Rm { .. }
        | Cmd::Cp { .. }
        | Cmd::Mv { .. }) => commands::objects::run(cmd, &*r, json_out).await,
        cmd @ (Cmd::Status { .. }
        | Cmd::Log { .. }
        | Cmd::Verify { .. }
        | Cmd::Show { .. }
        | Cmd::Diff { .. }) => commands::history::run(cmd, &*r, json_out).await,
        cmd @ (Cmd::Commit { .. } | Cmd::Merge { .. } | Cmd::Reset { .. } | Cmd::Revert { .. }) => {
            commands::changes::run(cmd, &*r, author, json_out).await
        }
        cmd @ (Cmd::Fsck { .. } | Cmd::Gc { .. }) => {
            commands::maintenance::run(cmd, &*r, json_out).await
        }
    }
}
