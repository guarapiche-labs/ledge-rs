//! Logs (tracing) and Prometheus metrics.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use ledge_rs_core::{QueueObserver, QueueRejection};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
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
        .set_buckets_for_metric(
            Matcher::Full("ledge_merge_batch_size".into()),
            &[1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0],
        )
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

/// The merge queue's metrics (design 0019, "Observability"), labelled by
/// repository only, to keep cardinality low:
/// - `ledge_merge_queue_waiting{repo}`: merges waiting, over all branches;
/// - `ledge_merge_batch_size{repo}`: merges per compare-and-swap (histogram);
/// - `ledge_merge_queue_wait_seconds{repo}`: queued to published (histogram);
/// - `ledge_merge_queue_rejected_total{repo,reason}`: `full`, `paths`, `deadline`;
/// - `ledge_ref_cas_retries_total{repo,op}`: lost compare-and-swaps (`op="merge"`);
/// - `ledge_merge_turns_requested_total{repo}`: batches that kept losing to
///   another process and asked for a turn (design 0025);
/// - `ledge_merge_yield_seconds{repo}`: time spent leaving the branch to one
///   that asked (histogram).
#[derive(Debug, Default)]
pub struct QueueMetrics {
    /// Waiting merges per (repository, branch), summed per repository.
    waiting: Mutex<HashMap<(String, String), usize>>,
}

impl QueueObserver for QueueMetrics {
    #[allow(clippy::cast_precision_loss)] // counts far below 2^53
    fn waiting(&self, repo: &str, branch: &str, n: usize) {
        let mut w = self
            .waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if n == 0 {
            w.remove(&(repo.to_owned(), branch.to_owned()));
        } else {
            w.insert((repo.to_owned(), branch.to_owned()), n);
        }
        let total: usize = w
            .iter()
            .filter(|((r, _), _)| r == repo)
            .map(|(_, n)| n)
            .sum();
        drop(w);
        metrics::gauge!("ledge_merge_queue_waiting", "repo" => repo.to_owned()).set(total as f64);
    }

    #[allow(clippy::cast_precision_loss)] // at most the batch limit
    fn published(&self, repo: &str, _branch: &str, merges: usize) {
        metrics::histogram!("ledge_merge_batch_size", "repo" => repo.to_owned())
            .record(merges as f64);
    }

    fn waited(&self, repo: &str, _branch: &str, wait: Duration) {
        metrics::histogram!("ledge_merge_queue_wait_seconds", "repo" => repo.to_owned())
            .record(wait.as_secs_f64());
    }

    fn rejected(&self, repo: &str, _branch: &str, why: QueueRejection) {
        metrics::counter!(
            "ledge_merge_queue_rejected_total",
            "repo" => repo.to_owned(),
            "reason" => why.as_str()
        )
        .increment(1);
    }

    fn cas_retried(&self, repo: &str, _branch: &str) {
        metrics::counter!(
            "ledge_ref_cas_retries_total",
            "repo" => repo.to_owned(),
            "op" => "merge"
        )
        .increment(1);
    }

    fn turn_requested(&self, repo: &str, _branch: &str) {
        metrics::counter!("ledge_merge_turns_requested_total", "repo" => repo.to_owned())
            .increment(1);
    }

    fn yielded(&self, repo: &str, _branch: &str, wait: Duration) {
        metrics::histogram!("ledge_merge_yield_seconds", "repo" => repo.to_owned())
            .record(wait.as_secs_f64());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_metrics_sum_branches_and_go_back_down() {
        let recorder = PrometheusBuilder::new()
            .set_buckets_for_metric(
                Matcher::Full("ledge_merge_batch_size".into()),
                &[1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0],
            )
            .unwrap()
            .build_recorder();
        let handle = recorder.handle();
        let m = QueueMetrics::default();
        metrics::with_local_recorder(&recorder, || {
            m.waiting("sales", "main", 3);
            m.waiting("sales", "dev", 2);
            m.waiting("other", "main", 7);
        });
        let out = handle.render();
        assert!(
            out.contains("ledge_merge_queue_waiting{repo=\"sales\"} 5"),
            "{out}"
        );
        assert!(
            out.contains("ledge_merge_queue_waiting{repo=\"other\"} 7"),
            "{out}"
        );
        metrics::with_local_recorder(&recorder, || {
            m.waiting("sales", "main", 0);
            m.published("sales", "main", 3);
            m.waited("sales", "main", Duration::from_millis(40));
            m.rejected("sales", "main", QueueRejection::Full);
            m.cas_retried("sales", "main");
            m.turn_requested("sales", "main");
            m.yielded("sales", "main", Duration::from_millis(700));
        });
        let out = handle.render();
        assert!(
            out.contains("ledge_merge_queue_waiting{repo=\"sales\"} 2"),
            "{out}"
        );
        assert!(
            out.contains("ledge_merge_batch_size_bucket{repo=\"sales\",le=\"4\"} 1"),
            "{out}"
        );
        assert!(
            out.contains("ledge_merge_queue_wait_seconds_count{repo=\"sales\"} 1"),
            "{out}"
        );
        assert!(
            out.contains("ledge_merge_queue_rejected_total{repo=\"sales\",reason=\"full\"} 1"),
            "{out}"
        );
        assert!(
            out.contains("ledge_ref_cas_retries_total{repo=\"sales\",op=\"merge\"} 1"),
            "{out}"
        );
        assert!(
            out.contains("ledge_merge_turns_requested_total{repo=\"sales\"} 1"),
            "{out}"
        );
        assert!(
            out.contains("ledge_merge_yield_seconds_count{repo=\"sales\"} 1"),
            "{out}"
        );
    }
}
