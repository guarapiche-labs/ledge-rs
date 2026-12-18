//! `ledge-server`: the ledge HTTP service.

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use clap::{Parser, ValueEnum};
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::integrity::Integrity;
use ledge_rs_server::oidc::{Oidc, OidcConfig};
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::{AppState, Catalog, observability, router, ui};

/// Git-style version control for data lakes: the HTTP service.
#[derive(Debug, Parser)]
#[command(name = "ledge-server", version = ledge_rs_core::VERSION, about)]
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
    /// Log format.
    #[arg(long, env = "LEDGE_LOG_FORMAT", default_value = "text", value_parser = ["text", "json"])]
    log_format: String,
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
        });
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
    let mut auth = Authenticator::new(principals, oidc, args.admins.iter().cloned().collect());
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
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    observability::init_logging(&args.log_format);
    let metrics = observability::init_metrics();

    let (store, prefix) = ledge_rs_core::location::parse(&args.storage)?;
    let auth = match args.auth {
        AuthArg::None => {
            tracing::warn!(
                "AUTHENTICATION IS DISABLED (auth mode `none`): every caller is an admin. Local development only."
            );
            AuthMode::None
        }
        AuthArg::On => auth_on(&args, store.clone(), &prefix).await?,
    };
    let state = Arc::new(AppState {
        catalog: Catalog::new(store, prefix).with_committer("ledge-server"),
        auth,
    });
    state
        .catalog
        .ping()
        .await
        .map_err(|e| format!("storage {} unreachable: {e}", args.storage))?;

    let metrics_app = Router::new().route(
        "/metrics",
        get(move || std::future::ready(metrics.render())),
    );
    let metrics_listener = tokio::net::TcpListener::bind(args.metrics_listen).await?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(metrics_listener, metrics_app).await {
            tracing::error!("metrics listener failed: {e}");
        }
    });

    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(listen = %args.listen, metrics = %args.metrics_listen, storage = %args.storage, "ledge-server {} started", ledge_rs_core::VERSION);
    let mut app = router(state.clone());
    if args.ui {
        if args.session_key.is_none() && matches!(state.auth, AuthMode::Enforced(_)) {
            tracing::warn!(
                "LEDGE_SESSION_KEY is not set: UI sessions use a random key, so they end on restart and do not work across replicas"
            );
        }
        app = ui::mount(
            app,
            state,
            ui::UiConfig::new(args.session_key.as_deref(), args.ui_secure_cookies),
        );
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}
