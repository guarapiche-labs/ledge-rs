//! The command line: clap's types for every command and option.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Git-style version control for data lakes.
#[derive(Debug, Parser)]
#[command(name = "ledge", version = ledge_rs_core::VERSION, about, propagate_version = true)]
pub(crate) struct Cli {
    /// Repository location: a directory, `file:///path`, `s3://bucket/prefix`,
    /// `az://container/prefix`, or `https://server/<repo>` (a ledge-server; not
    /// for `ledge ui`, which reads storage directly).
    #[arg(long, env = "LEDGE_REPO", global = true, default_value = ".")]
    pub(crate) repo: String,
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    pub(crate) json: bool,
    /// Committer name recorded in commits.
    #[arg(
        long,
        env = "LEDGE_COMMITTER",
        global = true,
        default_value = "ledge-cli"
    )]
    pub(crate) committer: String,
    /// Author recorded in commits, if different from the committer (git `--author`).
    #[arg(long, env = "LEDGE_AUTHOR", global = true)]
    pub(crate) author: Option<String>,
    /// Embedded repositories only: sign every commit with this Ed25519 key
    /// (PKCS#8 PEM; ADR 0009). A server signs with its own key.
    #[arg(long, env = "LEDGE_SIGNING_KEY_FILE", global = true)]
    pub(crate) signing_key_file: Option<PathBuf>,
    /// Embedded repositories only: public keys (PEM bundle) whose commit
    /// signatures `ledge verify` trusts. A server uses its own.
    #[arg(long, env = "LEDGE_TRUSTED_KEYS_FILE", global = true)]
    pub(crate) trusted_keys_file: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) cmd: Cmd,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Cmd {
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
pub(crate) enum AccessAction {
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
pub(crate) enum AuditAction {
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
pub(crate) enum ProtectAction {
    /// List protected-branch patterns (default).
    List,
    /// Protect branches matching a pattern (`*` and `?` globs).
    Add { pattern: String },
    /// Stop protecting a pattern.
    Remove { pattern: String },
}

#[derive(Debug, Args)]
pub(crate) struct BranchArgs {
    /// Branch to create (omit to list).
    pub(crate) name: Option<String>,
    /// Where the new branch starts (default: the default branch).
    pub(crate) start: Option<String>,
    /// Delete the branch instead.
    #[arg(short = 'd', long, requires = "name")]
    pub(crate) delete: bool,
    /// List what can still be recovered: deleted branches and tags, and heads
    /// left by `reset --hard`.
    #[arg(long, conflicts_with_all = ["name", "delete"])]
    pub(crate) deleted: bool,
    /// Bring back a deleted branch, at its last commit.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["name", "delete", "deleted"])]
    pub(crate) restore: Option<String>,
    /// Stop keeping a deleted branch before its window ends (its ID in
    /// `--deleted`), so that `ledge gc` may delete its data.
    #[arg(long, value_name = "ID", conflicts_with_all = ["name", "delete", "deleted", "restore"])]
    pub(crate) purge: Option<String>,
    /// How many days branches deleted from now on stay recoverable (0: not
    /// at all).
    #[arg(long, value_name = "DAYS", conflicts_with_all = ["name", "delete", "deleted", "restore", "purge"])]
    pub(crate) recovery_window: Option<u32>,
}

impl BranchArgs {
    /// Whether one of the recovery options (design 0024) was given.
    pub(crate) fn is_recovery(&self) -> bool {
        self.deleted
            || self.restore.is_some()
            || self.purge.is_some()
            || self.recovery_window.is_some()
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum StrategyArg {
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
