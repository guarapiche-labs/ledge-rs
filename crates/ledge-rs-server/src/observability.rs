//! Logs (tracing) and Prometheus metrics.

use std::time::Instant;

use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use tracing_subscriber::EnvFilter;

/// Initialise logging: `text` for humans, `json` for production. Level from
/// `RUST_LOG` (default `info`).
pub fn init_logging(format: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    if format == "json" {
        builder.json().flatten_event(true).init();
    } else {
        builder.init();
    }
}

/// Install the Prometheus recorder; render with [`PrometheusHandle::render`].
///
/// # Panics
/// If a global metrics recorder is already installed.
#[must_use]
pub fn init_metrics() -> PrometheusHandle {
    PrometheusBuilder::new()
        .set_buckets(&[
            0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
        ])
        .expect("valid buckets")
        .install_recorder()
        .expect("metrics recorder")
}

/// Middleware: `ledge_http_requests_total` and `ledge_http_request_duration_seconds`,
/// labelled by method, route template and status.
pub async fn track(req: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = req.method().to_string();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".to_owned(), |p| p.as_str().to_owned());
    let resp = next.run(req).await;
    let status = resp.status().as_u16().to_string();
    let labels = [("method", method), ("route", route), ("status", status)];
    metrics::counter!("ledge_http_requests_total", &labels).increment(1);
    metrics::histogram!("ledge_http_request_duration_seconds", &labels)
        .record(start.elapsed().as_secs_f64());
    resp
}

/// Publish the node and commit cache's numbers (#148), at scrape time:
/// `ledge_cache_bytes`, `ledge_cache_max_bytes`, `ledge_cache_entries`,
/// `ledge_cache_hits_total`, `ledge_cache_misses_total`.
#[allow(clippy::cast_precision_loss)] // byte and entry counts, far below 2^53
pub fn record_cache(s: &ledge_rs_core::CacheStats) {
    metrics::gauge!("ledge_cache_bytes").set(s.bytes as f64);
    metrics::gauge!("ledge_cache_max_bytes").set(s.max_bytes as f64);
    metrics::gauge!("ledge_cache_entries").set(s.entries as f64);
    metrics::counter!("ledge_cache_hits_total").absolute(s.hits);
    metrics::counter!("ledge_cache_misses_total").absolute(s.misses);
}
