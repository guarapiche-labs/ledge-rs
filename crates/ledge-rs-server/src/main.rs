//! `ledge-server`: the ledge HTTP service.

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use axum::serve::ListenerExt as _;
use clap::{Parser, ValueEnum};
use ledge_rs_server::audit::{Audit, AuditConfig, IpNet, StorageConfig};
use ledge_rs_server::compaction::AutoCompactor;
use ledge_rs_server::direct_reads::{
    DEFAULT_TTL_MINUTES, DirectReads, MAX_TTL_MINUTES, MIN_TTL_MINUTES,
};
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::integrity::Integrity;
use ledge_rs_server::limits::{BodyLimits, Limits, LimitsConfig};
use ledge_rs_server::oidc::{Oidc, OidcConfig};
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::{AppState, Catalog, observability, router_with_compaction, ui};

/// Git-style version control for data lakes: the HTTP service.
#[derive(Debug, Parser)]
#[command(name = "ledge-server", version = ledge_rs_core::VERSION, about)]
#[allow(clippy::struct_excessive_bools)] // CLI flags, one per setting
struct Args {
    /// Where repositories live: a directory, `file:///path`, `s3://bucket/prefix` or `az://container/prefix`
    /// (configured with the standard `AWS_*` or `AZURE_*` variables).
    #[arg(long, env = "LEDGE_STORAGE")]
    storage: String,
    /// API and probe listener.
    #[arg(long, env = "LEDGE_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,
    /// Prometheus `/metrics` listener (kept off the public port).
    #[arg(long, env = "LEDGE_METRICS_LISTEN", default_value = "0.0.0.0:9090")]
    metrics_listen: SocketAddr,
    /// Authentication mode. `none` is for local development only.
    #[arg(long, env = "LEDGE_AUTH_MODE", value_enum)]
    auth: AuthArg,
    /// Trusted OIDC issuer URL (repeatable, or comma-separated in the env var).
    #[arg(
        long = "oidc-issuer",
        env = "LEDGE_OIDC_ISSUERS",
        value_delimiter = ','
    )]
    oidc_issuers: Vec<String>,
    /// Required `aud` of OIDC tokens.
    #[arg(long, env = "LEDGE_OIDC_AUDIENCE")]
    oidc_audience: Option<String>,
    /// OIDC claim used as principal name (falls back to `sub`).
    #[arg(long, env = "LEDGE_OIDC_NAME_CLAIM", default_value = "email")]
    oidc_name_claim: String,
    /// OIDC claim holding the caller's groups, for `group:` role bindings
    /// (a list of strings, or one string). Empty: groups are not read.
    #[arg(long, env = "LEDGE_OIDC_GROUPS_CLAIM", default_value = "groups")]
    oidc_groups_claim: String,
    /// Extra CA certificates (PEM) trusted for OIDC discovery and JWKS, e.g.
    /// the cluster CA when the issuer is the Kubernetes API server.
    #[arg(long, env = "LEDGE_OIDC_CA_FILE")]
    oidc_ca_file: Option<std::path::PathBuf>,
    /// File with a bearer token sent with OIDC discovery and JWKS requests
    /// (re-read on every fetch), e.g. a service-account token.
    #[arg(long, env = "LEDGE_OIDC_DISCOVERY_TOKEN_FILE")]
    oidc_discovery_token_file: Option<std::path::PathBuf>,
    /// OIDC principal names that are admins (comma-separated in the env var).
    #[arg(long, env = "LEDGE_ADMINS", value_delimiter = ',')]
    admins: Vec<String>,
    /// Role every authenticated principal has in every repository (`reader`,
    /// `writer`, `maintainer`, `admin`). Unset: only explicit bindings (ADR 0008).
    #[arg(long, env = "LEDGE_DEFAULT_ROLE")]
    default_role: Option<ledge_rs_server::access::Role>,
    /// Name of the bootstrap admin service principal.
    #[arg(long, env = "LEDGE_BOOTSTRAP_ADMIN_NAME", default_value = "admin")]
    bootstrap_admin_name: String,
    /// Access key id of the bootstrap admin (created or rotated at startup).
    #[arg(long, env = "LEDGE_BOOTSTRAP_ADMIN_KEY_ID", hide_env_values = true)]
    bootstrap_admin_key_id: Option<String>,
    /// Secret of the bootstrap admin key (from a Kubernetes Secret).
    #[arg(long, env = "LEDGE_BOOTSTRAP_ADMIN_SECRET", hide_env_values = true)]
    bootstrap_admin_secret: Option<String>,
    /// Serve the web UI at `/ui`.
    #[arg(long, env = "LEDGE_UI", default_value_t = true, action = clap::ArgAction::Set)]
    ui: bool,
    /// Secret that signs UI session cookies; set the same value on every
    /// replica. Unset: a random key (sessions end on restart).
    #[arg(long, env = "LEDGE_SESSION_KEY", hide_env_values = true)]
    session_key: Option<String>,
    /// Mark UI session cookies `Secure` (HTTPS only). Turn off only for plain-HTTP development.
    #[arg(long, env = "LEDGE_UI_SECURE_COOKIES", default_value_t = true, action = clap::ArgAction::Set)]
    ui_secure_cookies: bool,
    /// Secret (32+ characters) that MACs service-principal and role-binding
    /// records, so records written straight into storage are ignored
    /// (design 0004, layer 4). Keep it outside the bucket.
    #[arg(long, env = "LEDGE_INTEGRITY_KEY", hide_env_values = true)]
    integrity_key: Option<String>,
    /// The previous integrity secret, during a rotation: records MAC'd with
    /// it are accepted and resealed at startup.
    #[arg(long, env = "LEDGE_INTEGRITY_KEY_PREVIOUS", hide_env_values = true)]
    integrity_key_previous: Option<String>,
    /// Seal records that have no MAC yet at startup (once, when turning
    /// integrity on for an existing deployment whose records you trust).
    #[arg(long, env = "LEDGE_INTEGRITY_ADOPT_UNSEALED", default_value_t = false, action = clap::ArgAction::Set)]
    integrity_adopt_unsealed: bool,
    /// Ed25519 private key (PKCS#8 PEM) that signs every commit (ADR 0009),
    /// e.g. from `openssl genpkey -algorithm ed25519`, mounted from a Secret.
    #[arg(long, env = "LEDGE_SIGNING_KEY_FILE")]
    signing_key_file: Option<std::path::PathBuf>,
    /// Further trusted public keys (PEM bundle), e.g. previous signing keys
    /// after a rotation.
    #[arg(long, env = "LEDGE_TRUSTED_KEYS_FILE")]
    trusted_keys_file: Option<std::path::PathBuf>,
    /// Memory budget, in MiB, for cached tree nodes and commits, shared by
    /// all repositories (#148). Keep it well below the pod's memory limit.
    #[arg(long, env = "LEDGE_CACHE_MIB", default_value_t = 128)]
    cache_mib: u64,
    /// Merges waiting per branch before more are refused with
    /// `concurrent-update` (design 0019).
    #[arg(long, env = "LEDGE_MERGE_QUEUE_MAX_WAITING", default_value_t = 256)]
    merge_queue_max_waiting: usize,
    /// Changed paths waiting per branch (their sum): bounds the queue's memory.
    #[arg(
        long,
        env = "LEDGE_MERGE_QUEUE_MAX_WAITING_PATHS",
        default_value_t = 1_000_000
    )]
    merge_queue_max_waiting_paths: usize,
    /// Seconds a merge may wait for its batch; then it fails with
    /// `concurrent-update`. Keep it below the ingress timeout.
    #[arg(long, env = "LEDGE_MERGE_QUEUE_MAX_WAIT_SECONDS", default_value_t = 30)]
    merge_queue_max_wait_seconds: u64,
    /// Merges per batch (one compare-and-swap).
    #[arg(long, env = "LEDGE_MERGE_BATCH_MAX_MERGES", default_value_t = 32)]
    merge_batch_max_merges: usize,
    /// Changed paths per batch; a larger merge is published alone.
    #[arg(long, env = "LEDGE_MERGE_BATCH_MAX_PATHS", default_value_t = 100_000)]
    merge_batch_max_paths: usize,
    /// DNS name of all replicas (a headless Service): merges are routed to
    /// the replica that owns their branch (design 0019). Needs `--pod-ip`.
    #[arg(long, env = "LEDGE_PEERS")]
    peers: Option<String>,
    /// This replica's own address among `--peers` (the pod IP).
    #[arg(long, env = "LEDGE_POD_IP")]
    pod_ip: Option<std::net::IpAddr>,
    /// Emit audit JSON lines on the `ledge::audit` tracing target (stdout; design 0012).
    #[arg(long, env = "LEDGE_AUDIT_LOG", default_value_t = true, action = clap::ArgAction::Set)]
    audit_log: bool,
    /// Write MAC-chained audit batches into `_ledge/audit/` (needs `LEDGE_INTEGRITY_KEY`).
    #[arg(long, env = "LEDGE_AUDIT_STORAGE", default_value_t = true, action = clap::ArgAction::Set)]
    audit_storage: bool,
    /// Batch flush interval (seconds) for the storage audit sink (`>= 1`).
    #[arg(long, env = "LEDGE_AUDIT_FLUSH_SECONDS", default_value_t = 5)]
    audit_flush_seconds: u64,
    /// Flush every audited request to storage synchronously before returning the response.
    #[arg(long, env = "LEDGE_AUDIT_STORAGE_SYNC", default_value_t = false, action = clap::ArgAction::Set)]
    audit_storage_sync: bool,
    /// Audit read requests too, not only changes (design 0012).
    #[arg(long, env = "LEDGE_AUDIT_READS", default_value_t = true, action = clap::ArgAction::Set)]
    audit_reads: bool,
    /// Audit events list a commit's changed paths up to this many; above it, only the count.
    #[arg(long, env = "LEDGE_AUDIT_MAX_PATHS", default_value_t = 100)]
    audit_max_paths: usize,
    /// Proxies (IPs or CIDRs, comma-separated) whose `X-Forwarded-For` header is trusted.
    #[arg(
        long = "audit-trusted-proxy",
        env = "LEDGE_AUDIT_TRUSTED_PROXIES",
        value_delimiter = ','
    )]
    audit_trusted_proxies: Vec<IpNet>,
    /// Log format.
    #[arg(long, env = "LEDGE_LOG_FORMAT", default_value = "text", value_parser = ["text", "json"])]
    log_format: String,
    /// Requests per second per principal, per replica (0: no limit; design 0014).
    /// Only with authentication on.
    #[arg(long, env = "LEDGE_RATE_LIMIT_RPS", default_value_t = 200.0)]
    rate_limit_rps: f64,
    /// Requests a principal may make at once before the rate applies.
    #[arg(long, env = "LEDGE_RATE_LIMIT_BURST", default_value_t = 1000)]
    rate_limit_burst: u32,
    /// Principals that are never rate-limited (comma-separated).
    #[arg(
        long = "rate-limit-exempt",
        env = "LEDGE_RATE_LIMIT_EXEMPT",
        value_delimiter = ','
    )]
    rate_limit_exempt: Vec<String>,
    /// Failed authentications per minute per client IP before it is refused
    /// without checking credentials (0: no limit). The client IP is read from
    /// `X-Forwarded-For` only behind `LEDGE_AUDIT_TRUSTED_PROXIES`.
    #[arg(long, env = "LEDGE_AUTH_FAILURES_PER_MINUTE", default_value_t = 30)]
    auth_failures_per_minute: u32,
    /// Largest JSON or form request body, in MiB.
    #[arg(long, env = "LEDGE_MAX_JSON_BODY_MIB", default_value_t = 2)]
    max_json_body_mib: u32,
    /// Largest uploaded object, in MiB (0: unlimited).
    #[arg(long, env = "LEDGE_MAX_OBJECT_MIB", default_value_t = 0)]
    max_object_mib: u64,
    /// Issue presigned `GET` URLs for direct reads (`POST .../locations`; design 0028).
    #[arg(long, env = "LEDGE_DIRECT_READS", default_value_t = true, action = clap::ArgAction::Set)]
    direct_reads: bool,
    /// Lifetime of presigned direct-read URLs, in minutes (1..=60).
    #[arg(long, env = "LEDGE_DIRECT_READS_TTL", default_value_t = DEFAULT_TTL_MINUTES)]
    direct_reads_ttl: u64,
    /// Allow callers to opt in to plain bucket URIs (`s3://` / `az://`).
    /// Relaxes design 0004: clients read directly with their own bucket
    /// credentials, bypassing ledge authorization and audit logging.
    #[arg(long, env = "LEDGE_DIRECT_READS_ALLOW_PLAIN", default_value_t = false, action = clap::ArgAction::Set)]
    direct_reads_allow_plain: bool,
    /// Compact a branch's staging area in the background after this many staged
    /// writes on a replica (0: off; design 0026). Enable only once every writer
    /// is upgraded.
    #[arg(long, env = "LEDGE_STAGING_COMPACT_AFTER", default_value_t = 0)]
    staging_compact_after: usize,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AuthArg {
    /// No authentication: every caller is an admin named `anonymous`.
    None,
    /// OIDC bearer tokens and/or service-principal access keys.
    On,
}

async fn auth_on(
    args: &Args,
    store: Arc<dyn object_store::ObjectStore>,
    prefix: &str,
) -> Result<AuthMode, Box<dyn std::error::Error>> {
    let integrity = if let Some(k) = &args.integrity_key {
        let i = Integrity::new(k, args.integrity_key_previous.as_deref())?;
        tracing::info!("record integrity on: principals and role bindings carry MACs");
        Some(Arc::new(i))
    } else {
        if args.integrity_adopt_unsealed {
            return Err("LEDGE_INTEGRITY_ADOPT_UNSEALED needs LEDGE_INTEGRITY_KEY".into());
        }
        None
    };
    let principals = PrincipalStore::new(store, prefix).with_integrity(integrity.clone());
    if integrity.is_some() {
        for (name, what) in principals.reseal(args.integrity_adopt_unsealed).await? {
            tracing::warn!(principal = name, "integrity: {what}");
        }
    }
    match (&args.bootstrap_admin_key_id, &args.bootstrap_admin_secret) {
        (Some(id), Some(secret)) => {
            principals
                .bootstrap_admin(&args.bootstrap_admin_name, id, secret)
                .await?;
            tracing::info!(principal = %args.bootstrap_admin_name, key = %id, "bootstrap admin ready");
        }
        (None, None) => {}
        _ => return Err(
            "set both LEDGE_BOOTSTRAP_ADMIN_KEY_ID and LEDGE_BOOTSTRAP_ADMIN_SECRET, or neither"
                .into(),
        ),
    }
    let oidc = if args.oidc_issuers.is_empty() {
        None
    } else {
        let audience = args
            .oidc_audience
            .clone()
            .ok_or("LEDGE_OIDC_AUDIENCE is required when OIDC issuers are configured")?;
        let oidc = Oidc::new(OidcConfig {
            issuers: args.oidc_issuers.clone(),
            audience,
            name_claim: args.oidc_name_claim.clone(),
            groups_claim: args.oidc_groups_claim.clone(),
            ca_pem: match &args.oidc_ca_file {
                Some(p) => Some(
                    std::fs::read_to_string(p)
                        .map_err(|e| format!("LEDGE_OIDC_CA_FILE {}: {e}", p.display()))?,
                ),
                None => None,
            },
            discovery_token_file: args.oidc_discovery_token_file.clone(),
        })?;
        if let Err(e) = oidc.warm_up().await {
            tracing::warn!("OIDC discovery failed at startup (will retry on demand): {e}");
        }
        Some(oidc)
    };
    if oidc.is_none()
        && args.bootstrap_admin_key_id.is_none()
        && principals.list().await?.is_empty()
    {
        return Err("auth is on, but there is no OIDC issuer, no bootstrap admin and no service principal: nobody could ever log in".into());
    }
    tracing::info!(oidc_issuers = ?args.oidc_issuers, admins = ?args.admins, "authentication enabled");
    let limits = Limits::new(LimitsConfig {
        per_second: args.rate_limit_rps,
        burst: args.rate_limit_burst,
        exempt: args.rate_limit_exempt.iter().cloned().collect(),
        auth_failures_per_minute: args.auth_failures_per_minute,
        trusted_proxies: args.audit_trusted_proxies.clone(),
    });
    tracing::info!(
        rate_limit_rps = args.rate_limit_rps,
        rate_limit_burst = args.rate_limit_burst,
        auth_failures_per_minute = args.auth_failures_per_minute,
        "request limits (per replica; 0 is off)"
    );
    let mut auth = Authenticator::new(principals, oidc, args.admins.iter().cloned().collect())
        .with_limits(limits);
    if let Some(what) = auth.access.reseal(args.integrity_adopt_unsealed).await? {
        tracing::warn!("integrity: role bindings {what}");
    }
    auth.access.set_default_role(args.default_role);
    if let Some(r) = args.default_role {
        tracing::warn!(
            role = r.as_str(),
            "LEDGE_DEFAULT_ROLE: every authenticated principal has this role in every repository"
        );
    }
    Ok(AuthMode::Enforced(Arc::new(auth)))
}

/// The merge queue's limits from the flags (design 0019, "Limits").
fn merge_queue_options(args: &Args) -> Result<ledge_rs_core::MergeQueueOptions, String> {
    let limits = [
        ("--merge-queue-max-waiting", args.merge_queue_max_waiting),
        (
            "--merge-queue-max-waiting-paths",
            args.merge_queue_max_waiting_paths,
        ),
        ("--merge-batch-max-merges", args.merge_batch_max_merges),
        ("--merge-batch-max-paths", args.merge_batch_max_paths),
    ];
    if let Some((flag, _)) = limits.iter().find(|(_, v)| *v == 0) {
        return Err(format!("{flag} must be at least 1"));
    }
    if args.merge_queue_max_wait_seconds == 0 {
        return Err("--merge-queue-max-wait-seconds must be at least 1".into());
    }
    Ok(ledge_rs_core::MergeQueueOptions {
        max_waiting: args.merge_queue_max_waiting,
        max_waiting_paths: args.merge_queue_max_waiting_paths,
        max_wait: std::time::Duration::from_secs(args.merge_queue_max_wait_seconds),
        batch_max_merges: args.merge_batch_max_merges,
        batch_max_paths: args.merge_batch_max_paths,
    })
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = term => {},
    }
    tracing::info!("shutdown signal received; draining in-flight requests");
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if args.audit_flush_seconds == 0 {
        return Err("LEDGE_AUDIT_FLUSH_SECONDS must be at least 1".into());
    }
    if !(MIN_TTL_MINUTES..=MAX_TTL_MINUTES).contains(&args.direct_reads_ttl) {
        return Err(format!(
            "LEDGE_DIRECT_READS_TTL must be between {MIN_TTL_MINUTES} and {MAX_TTL_MINUTES} minutes"
        )
        .into());
    }
    observability::init_logging(&args.log_format);
    let metrics = observability::init_metrics();

    let parsed_location = ledge_rs_core::location::parse_full(&args.storage)?;
    let (store, prefix) = (parsed_location.store, parsed_location.prefix);
    let direct_reads = Arc::new(DirectReads {
        enabled: args.direct_reads,
        ttl: std::time::Duration::from_secs(args.direct_reads_ttl * 60),
        allow_plain: args.direct_reads_allow_plain,
        signer: parsed_location.signer,
        plain_base: parsed_location.plain_base,
    });
    if args.direct_reads_allow_plain {
        tracing::warn!(
            "LEDGE_DIRECT_READS_ALLOW_PLAIN=true: clients that pass plain=true receive raw bucket URIs and read directly with their own storage credentials, bypassing ledge authorization and audit logging"
        );
    }
    let root_store = ledge_rs_core::Store::new(store.clone(), &prefix);
    let audit_storage = match (args.audit_storage, args.integrity_key.as_deref()) {
        (true, Some(secret)) => {
            let key = ledge_rs_core::AuditKey::new(secret, args.integrity_key_previous.as_deref())?;
            let window = if args.audit_storage_sync {
                0.0
            } else {
                #[allow(clippy::cast_precision_loss)]
                {
                    args.audit_flush_seconds as f64
                }
            };
            metrics::gauge!("ledge_audit_storage_enabled").set(1.0);
            metrics::gauge!("ledge_audit_flush_window_seconds").set(window);
            if args.audit_storage_sync {
                tracing::info!(
                    log = args.audit_log,
                    reads = args.audit_reads,
                    "audit log: storage sink enabled in synchronous mode (0 s flush window)"
                );
            } else {
                tracing::info!(
                    log = args.audit_log,
                    reads = args.audit_reads,
                    flush_seconds = args.audit_flush_seconds,
                    "audit log: storage sink enabled under _ledge/audit/ (a sudden crash may lose up to {} s of buffered events; set LEDGE_AUDIT_STORAGE_SYNC=true for 0 s)",
                    args.audit_flush_seconds
                );
            }
            Some(StorageConfig {
                store: root_store,
                key,
                flush_interval: std::time::Duration::from_secs(args.audit_flush_seconds),
                sync: args.audit_storage_sync,
                replica: None,
            })
        }
        (true, None) => {
            metrics::gauge!("ledge_audit_storage_enabled").set(0.0);
            metrics::gauge!("ledge_audit_flush_window_seconds").set(0.0);
            tracing::warn!(
                log = args.audit_log,
                reads = args.audit_reads,
                "LEDGE_INTEGRITY_KEY is not set: the authoritative _ledge/audit/ storage sink is DISABLED (ledge_audit_storage_enabled=0)"
            );
            None
        }
        (false, _) => {
            metrics::gauge!("ledge_audit_storage_enabled").set(0.0);
            metrics::gauge!("ledge_audit_flush_window_seconds").set(0.0);
            tracing::info!(
                log = args.audit_log,
                reads = args.audit_reads,
                "audit log: storage sink disabled by LEDGE_AUDIT_STORAGE=false"
            );
            None
        }
    };
    let audit = Audit::start(AuditConfig {
        log: args.audit_log,
        reads: args.audit_reads,
        trusted_proxies: args.audit_trusted_proxies.clone(),
        storage: audit_storage,
    })
    .await;

    let auth = match args.auth {
        AuthArg::None => {
            tracing::warn!(
                "AUTHENTICATION IS DISABLED (auth mode `none`): every caller is an admin. Local development only."
            );
            AuthMode::None
        }
        AuthArg::On => auth_on(&args, store.clone(), &prefix).await?,
    };
    let signer = match &args.signing_key_file {
        Some(path) => {
            let pem = std::fs::read_to_string(path)
                .map_err(|e| format!("LEDGE_SIGNING_KEY_FILE {}: {e}", path.display()))?;
            let key = ledge_rs_core::SigningKey::from_pem(&pem)?;
            tracing::info!(key = key.id(), "commits are signed (ADR 0009)");
            Some(Arc::new(key))
        }
        None => None,
    };
    let trusted = match &args.trusted_keys_file {
        Some(path) => {
            let pem = std::fs::read_to_string(path)
                .map_err(|e| format!("LEDGE_TRUSTED_KEYS_FILE {}: {e}", path.display()))?;
            Some(Arc::new(ledge_rs_core::TrustedKeys::from_pem_bundle(&pem)?))
        }
        None => None,
    };
    let observer: Arc<dyn ledge_rs_core::RefObserver> = audit.clone();
    let state = Arc::new(AppState {
        catalog: Catalog::new(store, prefix)
            .with_committer("ledge-server")
            .with_signing(signer, trusted)
            .with_cache(ledge_rs_core::Cache::new(args.cache_mib << 20))
            .with_observer(observer, args.audit_max_paths)
            .with_merge_queue(
                merge_queue_options(&args)?,
                Some(Arc::new(observability::QueueMetrics::default())),
            ),
        auth,
    });
    state
        .catalog
        .ping()
        .await
        .map_err(|e| format!("storage {} unreachable: {e}", args.storage))?;

    let cache = state.catalog.cache().clone();
    let metrics_app = Router::new().route(
        "/metrics",
        get(move || {
            ledge_rs_server::observability::record_cache(&cache.stats());
            std::future::ready(metrics.render())
        }),
    );
    let metrics_listener = tokio::net::TcpListener::bind(args.metrics_listen).await?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(metrics_listener, metrics_app).await {
            tracing::error!("metrics listener failed: {e}");
        }
    });

    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(listen = %args.listen, metrics = %args.metrics_listen, storage = %args.storage, "ledge-server {} started", ledge_rs_core::VERSION);
    let mib = |n: u64, what: &str| {
        n.checked_mul(1 << 20)
            .ok_or_else(|| format!("{what}: {n} MiB is too large"))
    };
    let body_limits = BodyLimits {
        json: usize::try_from(mib(
            u64::from(args.max_json_body_mib),
            "LEDGE_MAX_JSON_BODY_MIB",
        )?)?,
        object: match args.max_object_mib {
            0 => None,
            n => Some(mib(n, "LEDGE_MAX_OBJECT_MIB")?),
        },
    };
    let routing = match (&args.peers, args.pod_ip) {
        (Some(name), Some(ip)) => {
            let me = SocketAddr::new(ip, args.listen.port());
            // The owner's own deadline answers first.
            let timeout = std::time::Duration::from_secs(
                args.merge_queue_max_wait_seconds.saturating_add(10),
            );
            tracing::info!(peers = %name, me = %me, "routing merges to each branch's replica");
            Some(ledge_rs_server::routing::Routing::from_dns(
                name.clone(),
                me,
                timeout,
            ))
        }
        (Some(_), None) => return Err("--peers needs --pod-ip (LEDGE_POD_IP)".into()),
        (None, _) => None,
    };
    let compactor = Arc::new(AutoCompactor::new(args.staging_compact_after));
    let mut app = router_with_compaction(
        state.clone(),
        audit.clone(),
        body_limits,
        routing,
        direct_reads,
        compactor,
    );
    if args.ui {
        if args.session_key.is_none() && matches!(state.auth, AuthMode::Enforced(_)) {
            tracing::warn!(
                "LEDGE_SESSION_KEY is not set: UI sessions use a random key, so they end on restart and do not work across replicas"
            );
        }
        app = ui::mount_with_audit(
            app,
            state,
            ui::UiConfig::new(args.session_key.as_deref(), args.ui_secure_cookies),
            audit.clone(),
        );
    }
    // TCP_NODELAY: responses go out as headers plus body chunks; with Nagle
    // on, a keep-alive client that delays its ACK stalls each small response
    // by ~40 ms (measured: 42 ms per 4 KiB read from a local-disk store).
    let listener = listener.tap_io(|tcp| {
        if let Err(e) = tcp.set_nodelay(true) {
            tracing::warn!("TCP_NODELAY: {e}");
        }
    });
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    audit.shutdown().await;
    Ok(())
}
