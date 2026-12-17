//! `ledge-server`: the ledge HTTP service.

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use clap::{Parser, ValueEnum};
use ledge_rs_server::identity::AuthMode;
use ledge_rs_server::{AppState, Catalog, observability, router};

/// Git-style version control for data lakes: the HTTP service.
#[derive(Debug, Parser)]
#[command(name = "ledge-server", version = ledge_rs_core::VERSION, about)]
struct Args {
    /// Where repositories live: a directory, `file:///path`, or `s3://bucket/prefix`
    /// (S3 configured with the standard `AWS_*` variables).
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
    /// Log format.
    #[arg(long, env = "LEDGE_LOG_FORMAT", default_value = "text", value_parser = ["text", "json"])]
    log_format: String,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AuthArg {
    /// No authentication: every caller is an admin named `anonymous`.
    None,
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

    let auth = match args.auth {
        AuthArg::None => {
            tracing::warn!(
                "AUTHENTICATION IS DISABLED (auth mode `none`): every caller is an admin. Local development only."
            );
            AuthMode::None
        }
    };
    let (store, prefix) = ledge_rs_core::location::parse(&args.storage)?;
    let state = Arc::new(AppState {
        catalog: Catalog::new(store, prefix),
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
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}
