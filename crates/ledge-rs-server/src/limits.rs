//! Request limits (design 0014): a per-principal rate limit, a limit on
//! failed authentications per client IP (checked before any key is
//! verified), and body sizes.
//!
//! Rates use GCRA, the generic cell rate algorithm: each key keeps one
//! instant, the theoretical arrival time (TAT) of its next request. A
//! request is admitted if the TAT is at most `tolerance` ahead of now, and
//! moves it `interval` further. The state is per replica and in memory; the
//! map of keys is bounded.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::audit::IpNet;
use axum::http::StatusCode;

use crate::error::ApiError;

/// Keys tracked per limiter; past this, keys whose limit has fully
/// recovered are dropped, then the one closest to recovering.
const MAX_KEYS: usize = 100_000;

/// A rate: `per_second` on average, up to `burst` at once.
#[derive(Clone, Copy, Debug)]
pub struct Gcra {
    interval: Duration,
    tolerance: Duration,
}

impl Gcra {
    /// `None` (no limit) if either is zero, or the rate is not a positive
    /// number whose interval fits a `Duration`.
    #[must_use]
    pub fn new(per_second: f64, burst: u32) -> Option<Self> {
        if per_second.is_nan() || per_second <= 0.0 || burst == 0 {
            return None;
        }
        let interval = Duration::try_from_secs_f64(1.0 / per_second).ok()?;
        Some(Self {
            interval,
            tolerance: interval.checked_mul(burst - 1)?,
        })
    }

    /// One request per `interval`, no burst.
    const fn every(interval: Duration) -> Self {
        Self {
            interval,
            tolerance: Duration::ZERO,
        }
    }

    /// Admit a request with this TAT: the new TAT, or how long to wait.
    fn admit(self, tat: Option<Instant>, now: Instant) -> Result<Instant, Duration> {
        let tat = tat.map_or(now, |t| t.max(now));
        let ahead = tat - now;
        if ahead > self.tolerance {
            Err(ahead.saturating_sub(self.tolerance))
        } else {
            Ok(tat + self.interval)
        }
    }
}

/// A GCRA rate per key, with a bounded number of keys.
#[derive(Debug)]
pub struct Keyed {
    gcra: Gcra,
    tats: Mutex<HashMap<String, Instant>>,
}

impl Keyed {
    /// A limiter at this rate.
    #[must_use]
    pub fn new(gcra: Gcra) -> Self {
        Self {
            gcra,
            tats: Mutex::default(),
        }
    }

    fn tats(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.tats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Admit and charge one request for `key`, or say how long to wait.
    pub fn check(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let mut tats = self.tats();
        let tat = self.gcra.admit(tats.get(key).copied(), now)?;
        insert(&mut tats, key, tat, now);
        Ok(())
    }

    /// Whether `key` may make one more request, without charging it.
    pub fn peek(&self, key: &str, now: Instant) -> Result<(), Duration> {
        self.gcra
            .admit(self.tats().get(key).copied(), now)
            .map(|_| ())
    }

    /// Charge `key` for one request, admitted or not (failed authentications).
    pub fn charge(&self, key: &str, now: Instant) {
        let mut tats = self.tats();
        let tat = tats.get(key).copied().map_or(now, |t| t.max(now)) + self.gcra.interval;
        insert(&mut tats, key, tat, now);
    }
}

fn insert(tats: &mut HashMap<String, Instant>, key: &str, tat: Instant, now: Instant) {
    if tats.len() >= MAX_KEYS && !tats.contains_key(key) {
        // A key whose TAT has passed is as good as absent.
        tats.retain(|_, t| *t > now);
        if tats.len() >= MAX_KEYS
            && let Some(k) = tats.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone())
        {
            tats.remove(&k);
        }
    }
    tats.insert(key.to_owned(), tat);
}

/// Rate-limit settings (server flags; design 0014).
#[derive(Clone, Debug, Default)]
pub struct LimitsConfig {
    /// Requests per second per principal (0: off).
    pub per_second: f64,
    /// Burst per principal.
    pub burst: u32,
    /// Principals that are never rate-limited.
    pub exempt: HashSet<String>,
    /// Failed authentications per minute per client IP (0: off).
    pub auth_failures_per_minute: u32,
    /// Proxies whose `X-Forwarded-For` header is believed for the client IP.
    pub trusted_proxies: Vec<IpNet>,
}

/// The rate limits of one replica.
#[derive(Debug)]
pub struct Limits {
    principals: Option<Keyed>,
    exempt: HashSet<String>,
    failures: Option<Keyed>,
    /// One warning per key per minute while it is limited.
    warned: Keyed,
    /// For [`Limits::client_ip`].
    pub trusted_proxies: Vec<IpNet>,
}

impl Limits {
    /// Limits from settings; a zero rate turns that limit off.
    #[must_use]
    pub fn new(cfg: LimitsConfig) -> Self {
        let per_minute = f64::from(cfg.auth_failures_per_minute) / 60.0;
        Self {
            principals: Gcra::new(cfg.per_second, cfg.burst).map(Keyed::new),
            exempt: cfg.exempt,
            failures: Gcra::new(per_minute, cfg.auth_failures_per_minute).map(Keyed::new),
            warned: Keyed::new(Gcra::every(Duration::from_secs(60))),
            trusted_proxies: cfg.trusted_proxies,
        }
    }

    /// The client IP: the peer, or a trusted proxy's `X-Forwarded-For`.
    #[must_use]
    pub fn client_ip(&self, peer: Option<IpAddr>, xff: Option<&str>) -> String {
        crate::audit::resolve_client_ip(peer, xff, &self.trusted_proxies)
            .unwrap_or_else(|| "unknown".into())
    }

    /// Refuse a client that has failed to authenticate too often lately.
    pub fn check_failures(&self, ip: &str) -> Result<(), ApiError> {
        let Some(f) = &self.failures else {
            return Ok(());
        };
        f.peek(ip, Instant::now()).map_err(|wait| {
            self.limited(
                "auth_failures",
                ip,
                wait,
                "too many failed authentications from this address",
            )
        })
    }

    /// Count a failed authentication from `ip`.
    pub fn record_failure(&self, ip: &str) {
        if let Some(f) = &self.failures {
            f.charge(ip, Instant::now());
        }
    }

    /// Admit one request by `principal`.
    pub fn check_principal(&self, principal: &str) -> Result<(), ApiError> {
        let Some(p) = &self.principals else {
            return Ok(());
        };
        if self.exempt.contains(principal) {
            return Ok(());
        }
        p.check(principal, Instant::now())
            .map_err(|wait| self.limited("principal", principal, wait, "rate limit exceeded"))
    }

    fn limited(&self, limit: &'static str, key: &str, wait: Duration, detail: &str) -> ApiError {
        metrics::counter!("ledge_http_rate_limited_total", "limit" => limit).increment(1);
        if self
            .warned
            .check(&format!("{limit}:{key}"), Instant::now())
            .is_ok()
        {
            tracing::warn!(
                limit,
                key,
                "rate limited (logged at most once a minute per key)"
            );
        }
        rate_limited(detail, wait)
    }
}

/// `429 Too Many Requests` with `Retry-After` (whole seconds, at least 1).
#[must_use]
pub fn rate_limited(detail: &str, wait: Duration) -> ApiError {
    let mut e = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate-limited", detail);
    // the cast is exact: retry waits are at most hours
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let secs = (wait.as_secs_f64().ceil() as u64).max(1);
    e.retry_after = Some(secs);
    e
}

/// Body sizes (design 0014).
#[derive(Clone, Copy, Debug)]
pub struct BodyLimits {
    /// JSON and form bodies, in bytes.
    pub json: usize,
    /// Uploaded objects, in bytes (`None`: unlimited).
    pub object: Option<u64>,
}

impl Default for BodyLimits {
    fn default() -> Self {
        Self {
            json: 2 << 20,
            object: None,
        }
    }
}

/// `413 Content Too Large`.
#[must_use]
pub fn too_large(what: &'static str, limit: u64) -> ApiError {
    metrics::counter!("ledge_http_body_too_large_total", "kind" => what).increment(1);
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload-too-large",
        format!("the {what} is larger than this server accepts ({limit} bytes)"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gcra_admits_a_burst_then_the_rate() {
        let g = Keyed::new(Gcra::new(10.0, 3).unwrap());
        let t0 = Instant::now();
        for _ in 0..3 {
            g.check("a", t0).unwrap();
        }
        let wait = g.check("a", t0).unwrap_err();
        assert_eq!(wait, Duration::from_millis(100));
        // other keys are independent
        g.check("b", t0).unwrap();
        // after one interval, one more request
        g.check("a", t0 + Duration::from_millis(100)).unwrap();
        assert!(g.check("a", t0 + Duration::from_millis(100)).is_err());
        // a full recovery restores the burst
        let later = t0 + Duration::from_secs(1);
        for _ in 0..3 {
            g.check("a", later).unwrap();
        }
    }

    #[test]
    fn failures_are_charged_only_when_they_happen() {
        let f = Keyed::new(Gcra::new(1.0, 2).unwrap());
        let t0 = Instant::now();
        f.peek("ip", t0).unwrap();
        f.peek("ip", t0).unwrap(); // peeking is free
        f.charge("ip", t0);
        f.charge("ip", t0);
        assert_eq!(f.peek("ip", t0).unwrap_err(), Duration::from_secs(1));
        f.peek("ip", t0 + Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn zero_turns_a_limit_off() {
        assert!(Gcra::new(0.0, 10).is_none());
        assert!(Gcra::new(5.0, 0).is_none());
        // nonsense rates are no limit rather than a panic at startup
        assert!(Gcra::new(f64::NAN, 10).is_none());
        assert!(Gcra::new(-1.0, 10).is_none());
        assert!(Gcra::new(1e-300, 10).is_none());
        let l = Limits::new(LimitsConfig::default());
        for _ in 0..10_000 {
            l.check_principal("p").unwrap();
            l.record_failure("ip");
        }
        l.check_failures("ip").unwrap();
    }

    #[test]
    fn the_key_map_is_bounded() {
        let g = Keyed::new(Gcra::new(1.0, 1).unwrap());
        let t0 = Instant::now();
        for i in 0..MAX_KEYS + 10 {
            g.check(&i.to_string(), t0).unwrap();
        }
        assert_eq!(g.tats().len(), MAX_KEYS);
    }

    #[test]
    fn retry_after_is_whole_seconds() {
        assert_eq!(
            rate_limited("x", Duration::from_millis(1)).retry_after,
            Some(1)
        );
        assert_eq!(
            rate_limited("x", Duration::from_millis(2_100)).retry_after,
            Some(3)
        );
    }
}
