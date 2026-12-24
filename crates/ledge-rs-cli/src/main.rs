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

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use bytes::Bytes;
use clap::{Args, Parser, Subcommand, ValueEnum};
use ledge_rs_client::{Client, Credentials};
use ledge_rs_core::{
    Change, CopyOptions, DataCheck, Error, FsckOptions, GcOptions, MergeOptions, MergeStrategy,
    ObjectOptions, Repo, RepoOptions, Repository, ResetScope, SigningKey, TreeConfig, TrustedKeys,
};
use object_store::ObjectStore;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// `println!` for command output. If stdout is a closed pipe (`ledge log |
/// head -1`), `ledge` stops quietly with status 0, as `git` does, instead of
/// panicking like `println!` (#249).
macro_rules! outln {
    () => {
        write_out(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        write_out(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// Write to stdout; see [`outln!`].
fn write_out(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    if let Err(e) = std::io::stdout().lock().write_fmt(args) {
        stdout_failed(&e);
    }
}

/// Stdout can't be written: a closed pipe ends `ledge` quietly (status 0);
/// anything else is an error (status 1).
fn stdout_failed(e: &std::io::Error) -> ! {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    eprintln!("ledge: writing to stdout: {e}");
    std::process::exit(1);
}

/// Git-style version control for data lakes.
#[derive(Debug, Parser)]
#[command(name = "ledge", version = ledge_rs_core::VERSION, about, propagate_version = true)]
struct Cli {
    /// Repository location: a directory, `file:///path`, `s3://bucket/prefix`,
    /// `az://container/prefix`, or `https://server/<repo>` (a ledge-server; not
    /// for `ledge ui`, which reads storage directly).
    #[arg(long, env = "LEDGE_REPO", global = true, default_value = ".")]
    repo: String,
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,
    /// Committer name recorded in commits.
    #[arg(
        long,
        env = "LEDGE_COMMITTER",
        global = true,
        default_value = "ledge-cli"
    )]
    committer: String,
    /// Author recorded in commits, if different from the committer (git `--author`).
    #[arg(long, env = "LEDGE_AUTHOR", global = true)]
    author: Option<String>,
    /// Embedded repositories only: sign every commit with this Ed25519 key
    /// (PKCS#8 PEM; ADR 0009). A server signs with its own key.
    #[arg(long, env = "LEDGE_SIGNING_KEY_FILE", global = true)]
    signing_key_file: Option<PathBuf>,
    /// Embedded repositories only: public keys (PEM bundle) whose commit
    /// signatures `ledge verify` trusts. A server uses its own.
    #[arg(long, env = "LEDGE_TRUSTED_KEYS_FILE", global = true)]
    trusted_keys_file: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Create a repository.
    Init {
        /// Name of the default branch.
        #[arg(long, default_value = "main")]
        default_branch: String,
    },
    /// List branches, or create / delete one.
    Branch(BranchArgs),
    /// List tags, or create one.
    Tag {
        /// Tag to create (omit to list).
        name: Option<String>,
        /// Commit to tag.
        #[arg(default_value = "main")]
        reference: String,
    },
    /// Upload a local file (or `-` for stdin) to a path on a branch (uncommitted).
    Put {
        branch: String,
        /// Local file, or `-` for stdin.
        source: PathBuf,
        /// Destination path in the repository.
        path: String,
        #[arg(long)]
        content_type: Option<String>,
        /// User metadata, `key=value` (repeatable).
        #[arg(long = "meta", value_parser = parse_kv)]
        metadata: Vec<(String, String)>,
    },
    /// Print an object's bytes: `ledge cat <ref> <path>`.
    Cat { reference: String, path: String },
    /// Show an object's metadata.
    Stat { reference: String, path: String },
    /// List a directory at a ref: its files and sub-directories (`-R`: every
    /// path under the prefix). A branch includes uncommitted changes.
    Ls {
        reference: String,
        #[arg(default_value = "")]
        prefix: String,
        /// Recursive: every path starting with the prefix.
        #[arg(short = 'R', long)]
        recursive: bool,
    },
    /// Delete a path, or with `-r` a whole directory, on a branch (uncommitted).
    Rm {
        branch: String,
        path: String,
        /// Delete every path under the directory `path`.
        #[arg(short, long)]
        recursive: bool,
    },
    /// Copy without copying bytes (uncommitted): `ledge cp main a.csv b.csv`.
    Cp {
        branch: String,
        src: String,
        dst: String,
        /// Copy the directory `src` to `dst`.
        #[arg(short, long)]
        recursive: bool,
        /// Read the source at this ref (e.g. `main~3` to restore an old version).
        #[arg(long, value_name = "REF")]
        from_ref: Option<String>,
    },
    /// Move (rename) without copying bytes (uncommitted).
    Mv {
        branch: String,
        src: String,
        dst: String,
        /// Move the directory `src` to `dst`.
        #[arg(short, long)]
        recursive: bool,
    },
    /// Uncommitted changes on a branch.
    Status { branch: String },
    /// Commit uncommitted changes on a branch.
    Commit {
        branch: String,
        #[arg(short, long)]
        message: String,
        /// Commit metadata, `key=value` (repeatable).
        #[arg(long = "meta", value_parser = parse_kv)]
        metadata: Vec<(String, String)>,
    },
    /// First-parent history.
    Log {
        #[arg(default_value = "main")]
        reference: String,
        #[arg(short = 'n', long, default_value_t = 20)]
        max_count: usize,
        /// One line per commit.
        #[arg(long)]
        oneline: bool,
        /// Only commits that changed this path (after `--`): a file, and the
        /// directory `<path>/`; with a trailing `/`, only the directory.
        #[arg(last = true, value_name = "PATH")]
        path: Option<String>,
    },
    /// Check the commit signatures in a ref's history (ADR 0009): signed
    /// commits must verify with a trusted key, and no unsigned commit may
    /// follow a signed one. Exit code 7 if problems are found.
    Verify {
        /// Ref (default: the default branch).
        reference: Option<String>,
    },
    /// Show one commit.
    Show { reference: String },
    /// Committed differences between two refs.
    Diff {
        left: String,
        right: String,
        /// Only these paths (a file, and the directory `<path>/`).
        paths: Vec<String>,
        /// Row-level diffs of tabular files (CSV, TSV, Parquet, JSON lines).
        #[arg(long)]
        rows: bool,
    },
    /// Merge a ref into a (clean) branch.
    Merge {
        source: String,
        dest: String,
        #[arg(long, value_enum, default_value_t = StrategyArg::Fail)]
        strategy: StrategyArg,
        #[arg(short, long, default_value = "")]
        message: String,
    },
    /// Discard uncommitted changes, or with --hard move the branch to a ref.
    Reset {
        branch: String,
        /// With --hard: the commit to move to.
        target: Option<String>,
        /// Move the branch to TARGET and discard uncommitted changes.
        #[arg(long, requires = "target")]
        hard: bool,
        /// Only discard changes under this prefix.
        #[arg(long, conflicts_with_all = ["hard", "path"])]
        prefix: Option<String>,
        /// Only discard the change to this path.
        #[arg(long, conflicts_with = "hard")]
        path: Option<String>,
    },
    /// Record a commit that undoes another.
    Revert {
        branch: String,
        reference: String,
        /// Parent number for merge commits (git `-m`).
        #[arg(short = 'm', long)]
        mainline: Option<usize>,
    },
    /// Resolve a ref expression to a commit id.
    RevParse { reference: String },
    /// Branch protection: protected branches accept only merges.
    Protect {
        #[command(subcommand)]
        action: Option<ProtectAction>,
    },
    /// Role bindings on a ledge-server (global admins): who may do what where (ADR 0008).
    Access {
        /// Server URL; defaults to `--repo` without its last segment.
        #[arg(long, env = "LEDGE_SERVER")]
        server: Option<String>,
        #[command(subcommand)]
        action: AccessAction,
    },
    /// Read or verify the tamper-evident object-storage audit log (design 0012, #153).
    Audit {
        /// Server URL for `ledge audit log` (omit to read `--repo` storage directly).
        #[arg(long, env = "LEDGE_SERVER")]
        server: Option<String>,
        #[command(subcommand)]
        action: AuditAction,
    },
    /// Serve the web UI for `--repo`: one repository, or a catalog of them
    /// (a directory or bucket prefix with `repos/<name>/`, as ledge-server uses).
    /// `--repo` must be storage (a path, `s3://`, `az://`), not a server: a
    /// ledge-server serves the same UI itself, at `https://server/ui`.
    Ui {
        /// Listen address.
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: std::net::SocketAddr,
    },
    /// Check integrity: refs, commits, tree nodes, uncommitted records and
    /// data (design 0007). Exit code 7 if problems are found.
    Fsck {
        /// Also re-hash every data object (reads all the data).
        #[arg(long, conflicts_with = "sample")]
        verify_data: bool,
        /// Also re-hash a random fraction of the data objects (e.g. `0.01`).
        #[arg(long, value_name = "RATE")]
        sample: Option<f64>,
    },
    /// Delete unreferenced data objects and staging tokens (dry run unless --delete).
    Gc {
        /// Keep anything younger than this (`90s`, `30m`, `24h`, `7d`).
        #[arg(long, default_value = "24h", value_parser = parse_duration)]
        grace: std::time::Duration,
        /// Actually delete (default: report only).
        #[arg(long)]
        delete: bool,
    },
}

#[derive(Debug, Subcommand)]
enum AccessAction {
    /// List bindings.
    List,
    /// Grant a role: `ledge access grant writer service:ci --scope 'bronze-*'`.
    Grant {
        /// `reader`, `writer`, `maintainer` or `admin`.
        role: String,
        /// `user:<name>`, `group:<name>` or `service:<name>`.
        subject: String,
        /// Repository name or glob (default: every repository).
        #[arg(long, default_value = "*")]
        scope: String,
    },
    /// Revoke a binding by id.
    Revoke { id: String },
}

#[derive(Debug, Subcommand)]
enum AuditAction {
    /// Read events from the storage audit sink (via ledge-server or direct storage).
    Log {
        /// Lower time bound (`24h`, `30m`, `7d`, `YYYY-MM-DD`, or Unix ms).
        #[arg(long)]
        since: Option<String>,
        /// Filter to one repository name (overrides any repository segment in `--repo`).
        #[arg(long = "repository")]
        repository: Option<String>,
        /// Filter to one event kind (`ref`, `request` or `admin`).
        #[arg(long)]
        kind: Option<String>,
        /// Maximum most-recent matching events returned.
        #[arg(short = 'n', long, default_value_t = 200)]
        limit: usize,
    },
    /// Verify every replica's MAC-chained audit batches and `streams.json` in storage.
    /// Exit code 7 if tampering, sequence gaps or deleted streams are found.
    Verify {
        /// Storage root (`s3://…`, `az://…` or path; defaults to `--repo` / `LEDGE_STORAGE`).
        #[arg(long, env = "LEDGE_STORAGE")]
        storage: Option<String>,
        /// Integrity secret (32+ chars) used to verify batch and manifest MACs.
        #[arg(long, env = "LEDGE_INTEGRITY_KEY", hide_env_values = true)]
        integrity_key: Option<String>,
        /// Previous integrity secret during a key rotation.
        #[arg(long, env = "LEDGE_INTEGRITY_KEY_PREVIOUS", hide_env_values = true)]
        integrity_key_previous: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ProtectAction {
    /// List protected-branch patterns (default).
    List,
    /// Protect branches matching a pattern (`*` and `?` globs).
    Add { pattern: String },
    /// Stop protecting a pattern.
    Remove { pattern: String },
}

#[derive(Debug, Args)]
struct BranchArgs {
    /// Branch to create (omit to list).
    name: Option<String>,
    /// Where the new branch starts (default: the default branch).
    start: Option<String>,
    /// Delete the branch instead.
    #[arg(short = 'd', long, requires = "name")]
    delete: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum StrategyArg {
    Fail,
    SourceWins,
    DestWins,
}

fn parse_kv(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .ok_or_else(|| format!("expected key=value, got {s:?}"))
}

fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().map_err(|_| format!("invalid duration {s:?}"))?;
    let secs = match unit {
        "" | "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        "d" => n * 86_400,
        _ => return Err(format!("invalid duration unit in {s:?}; use s, m, h or d")),
    };
    Ok(std::time::Duration::from_secs(secs))
}

fn store_for(location: &str) -> Result<(Arc<dyn ObjectStore>, String), String> {
    ledge_rs_core::location::parse(location).map_err(|e| e.to_string())
}

fn kind(c: &Change) -> &'static str {
    match (&c.left, &c.right) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        _ => "changed",
    }
}

fn report_count(json_out: bool, verb: &str, n: usize) {
    if json_out {
        outln!("{}", json!({"count": n}));
    } else {
        let s = if n == 1 { "" } else { "s" };
        outln!("{verb} {n} path{s} (uncommitted)");
    }
}

fn print_changes(json_out: bool, changes: &[Change]) {
    if json_out {
        let v: Vec<_> = changes
            .iter()
            .map(|c| json!({"path": c.path, "change": kind(c)}))
            .collect();
        outln!("{}", serde_json::Value::Array(v));
    } else {
        for c in changes {
            let mark = match kind(c) {
                "added" => 'A',
                "removed" => 'D',
                _ => 'M',
            };
            outln!("{mark}\t{}", c.path);
        }
    }
}

/// `true` if `spec` names `path`: the path itself or a directory above it.
fn matches_path(spec: &str, path: &str) -> bool {
    let dir = spec.trim_end_matches('/');
    dir.is_empty() || path == spec || path.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

/// `diff --rows`: each changed file, and for tables its removed (`-`) and
/// added (`+`) rows. Files that can't be compared as tables say why.
#[cfg(feature = "tables")]
async fn print_row_diffs(
    json_out: bool,
    r: &dyn Repo,
    left: &str,
    right: &str,
    changes: &[Change],
) -> Result<(), Failure> {
    let mut out = Vec::new();
    for c in changes {
        let mark = match kind(c) {
            "added" => 'A',
            "removed" => 'D',
            _ => 'M',
        };
        let d = ledge_rs_tables::diff_rows(r, left, right, &c.path).await;
        if json_out {
            out.push(match d {
                Ok(d) => json!({
                    "path": c.path,
                    "change": kind(c),
                    "columns": d.schema.fields().iter().map(|f| f.name()).collect::<Vec<_>>(),
                    "removed": ledge_rs_tables::json_rows(&d.removed).map_err(|e| e.to_string())?,
                    "added": ledge_rs_tables::json_rows(&d.added).map_err(|e| e.to_string())?,
                }),
                Err(e) => json!({"path": c.path, "change": kind(c), "error": e.to_string()}),
            });
            continue;
        }
        match d {
            Ok(d) => {
                outln!(
                    "{mark}\t{}\t-{} +{} rows",
                    c.path,
                    d.removed.num_rows(),
                    d.added.num_rows()
                );
                let header: Vec<&str> = d
                    .schema
                    .fields()
                    .iter()
                    .map(|f| f.name().as_str())
                    .collect();
                outln!("\t±\t{}", header.join("\t"));
                for (sign, batch) in [('-', &d.removed), ('+', &d.added)] {
                    let rows = ledge_rs_tables::display_rows(batch, usize::MAX)
                        .map_err(|e| e.to_string())?;
                    for row in rows {
                        let cells: Vec<&str> =
                            row.iter().map(|v| v.as_deref().unwrap_or("")).collect();
                        outln!("\t{sign}\t{}", cells.join("\t"));
                    }
                }
            }
            Err(ledge_rs_tables::Error::NotTabular(_)) => outln!("{mark}\t{}", c.path),
            Err(e) => outln!("{mark}\t{}\t(no row diff: {e})", c.path),
        }
    }
    if json_out {
        outln!("{}", serde_json::Value::Array(out));
    }
    Ok(())
}

fn exit_code(e: &Error) -> u8 {
    match e {
        Error::NotFound(_) => 2,
        Error::Conflict(_) => 3,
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

#[allow(clippy::too_many_lines)] // one arm per subcommand
/// Open (or create, for `init`) the repository named by `--repo`:
/// `http(s)://server[/prefix]/<repo>` goes through ledge-server, anything else is embedded.
async fn open_repo(cli: &Cli, create: Option<&str>) -> Result<Arc<dyn Repo>, Failure> {
    if cli.repo.starts_with("http://") || cli.repo.starts_with("https://") {
        let (base, name) = cli
            .repo
            .trim_end_matches('/')
            .rsplit_once('/')
            .ok_or_else(|| format!("expected <server URL>/<repository>, got {}", cli.repo))?;
        let client = Client::new(base, Credentials::from_env())?;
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
fn not_built(what: &str, feature: &str) -> Failure {
    Failure::Other(format!(
        "{what} is not in this build of ledge: rebuild with the `{feature}` feature \
         (it is on by default; `cargo install ledge-rs-cli` includes it)"
    ))
}

/// The UI's view of `--repo`: a single repository, or a catalog.
#[cfg(feature = "ui")]
#[derive(Debug)]
struct SingleRepo {
    name: String,
    repo: Arc<dyn Repo>,
}

#[cfg(feature = "ui")]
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

/// Signing key and trusted keys for an embedded repository (ADR 0009).
fn signing_options(cli: &Cli) -> Result<RepoOptions, Failure> {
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

#[cfg(feature = "ui")]
async fn serve_ui(cli: &Cli, listen: std::net::SocketAddr) -> Result<(), Failure> {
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

async fn access(cli: &Cli, server: Option<&str>, action: &AccessAction) -> Result<(), Failure> {
    let base = match server {
        Some(s) => s.trim_end_matches('/').to_owned(),
        None if cli.repo.starts_with("http://") || cli.repo.starts_with("https://") => cli
            .repo
            .trim_end_matches('/')
            .rsplit_once('/')
            .map(|(b, _)| b.to_owned())
            .ok_or_else(|| format!("expected <server URL>/<repository>, got {}", cli.repo))?,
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

async fn audit_cmd(cli: &Cli, server: Option<&str>, action: &AuditAction) -> Result<(), Failure> {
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

#[allow(clippy::too_many_lines)] // one arm per subcommand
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
        Cmd::Put {
            branch,
            source,
            path,
            content_type,
            metadata,
        } => {
            let body = if source.as_os_str() == "-" {
                reader_stream(tokio::io::stdin())
            } else {
                reader_stream(tokio::fs::File::open(&source).await?)
            };
            let o = ObjectOptions {
                content_type,
                metadata: metadata.into_iter().collect(),
            };
            let e = r.put_stream(&branch, &path, body, &o).await?;
            if json_out {
                outln!(
                    "{}",
                    json!({"path": path, "size": e.size, "checksum": e.checksum})
                );
            }
        }
        Cmd::Cat { reference, path } => {
            let (_, mut stream) = r
                .read_stream(&reference, &path)
                .await?
                .ok_or_else(|| Error::NotFound(format!("{reference}:{path}")))?;
            let mut out = tokio::io::stdout();
            while let Some(chunk) = futures::TryStreamExt::try_next(&mut stream).await? {
                if let Err(e) = out.write_all(&chunk).await {
                    stdout_failed(&e);
                }
            }
            if let Err(e) = out.flush().await {
                stdout_failed(&e);
            }
        }
        Cmd::Stat { reference, path } => {
            let e = r
                .stat(&reference, &path)
                .await?
                .ok_or_else(|| Error::NotFound(format!("{reference}:{path}")))?;
            outln!(
                "{}",
                serde_json::to_string_pretty(&json!({"path": path, "entry": e}))
                    .expect("serializable")
            );
        }
        Cmd::Ls {
            reference,
            prefix,
            recursive: true,
        } => {
            let entries = r.list(&reference, &prefix).await?;
            if json_out {
                let v: Vec<_> = entries
                    .iter()
                    .map(|(p, e)| json!({"path": p, "type": "file", "size": e.size}))
                    .collect();
                outln!("{}", serde_json::Value::Array(v));
            } else {
                for (p, e) in entries {
                    outln!("{:>12}  {p}", e.size);
                }
            }
        }
        Cmd::Ls {
            reference, prefix, ..
        } => {
            let mut items: Vec<(String, Option<u64>)> = Vec::new();
            let mut after: Option<String> = None;
            loop {
                let page = r
                    .list_dir(&reference, &prefix, after.as_deref(), 1000)
                    .await?;
                items.extend(page.entries.into_iter().map(|(p, e)| (p, Some(e.size))));
                items.extend(page.prefixes.into_iter().map(|d| (d, None)));
                match page.next {
                    Some(n) => after = Some(n),
                    None => break,
                }
            }
            items.sort();
            if json_out {
                let v: Vec<_> = items
                    .iter()
                    .map(|(p, size)| match size {
                        Some(n) => json!({"path": p, "type": "file", "size": n}),
                        None => json!({"path": p, "type": "dir"}),
                    })
                    .collect();
                outln!("{}", serde_json::Value::Array(v));
            } else {
                for (p, size) in items {
                    match size {
                        Some(n) => outln!("{n:>12}  {p}"),
                        None => outln!("{:>12}  {p}", "dir"),
                    }
                }
            }
        }
        Cmd::Rm {
            branch,
            path,
            recursive: false,
        } => r.delete(&branch, &path).await?,
        Cmd::Rm { branch, path, .. } => {
            let n = r.delete_prefix(&branch, &path).await?;
            report_count(json_out, "Deleted", n);
        }
        Cmd::Cp {
            branch,
            src,
            dst,
            recursive,
            from_ref,
        } => {
            let opts = CopyOptions {
                source_ref: from_ref,
                recursive,
            };
            let n = r.copy(&branch, &src, &dst, &opts).await?;
            report_count(json_out, "Copied", n);
        }
        Cmd::Mv {
            branch,
            src,
            dst,
            recursive,
        } => {
            let n = r.rename(&branch, &src, &dst, recursive).await?;
            report_count(json_out, "Moved", n);
        }
        Cmd::Status { branch } => print_changes(json_out, &r.uncommitted(&branch).await?),
        Cmd::Commit {
            branch,
            message,
            metadata,
        } => {
            let c = r
                .commit(&branch, &message, metadata.into_iter().collect(), author)
                .await?;
            outln!(
                "{}",
                if json_out {
                    json!({"commit": c.to_string()}).to_string()
                } else {
                    c.to_string()
                }
            );
        }
        Cmd::Log {
            reference,
            max_count,
            oneline,
            path,
        } => {
            let log = match &path {
                Some(path) => r.history(&reference, path, max_count).await?,
                None => r.log(&reference, max_count).await?,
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
        }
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
                print_row_diffs(json_out, &*r, &left, &right, &changes).await?;
            } else {
                print_changes(json_out, &changes);
            }
            #[cfg(not(feature = "tables"))]
            print_changes(json_out, &changes);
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
        Cmd::Fsck {
            verify_data,
            sample,
        } => {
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
        }
        Cmd::Gc { grace, delete } => {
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
        }
    }
    Ok(())
}

/// Read `r` as a stream of chunks (constant memory, for `ledge put`).
fn reader_stream<R>(r: R) -> ledge_rs_core::UploadStream
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use futures::StreamExt as _;
    const CHUNK: usize = 1 << 20;
    futures::stream::try_unfold(r, |mut r| async move {
        let mut buf = vec![0u8; CHUNK];
        let n = r.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some((Bytes::from(buf), r)))
    })
    .boxed()
}
