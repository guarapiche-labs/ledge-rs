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

/// Keys tracked per limiter. When the map is full, keys whose limit has fully
/// recovered are swept (at most once per [`SWEEP_EVERY`]), and if it is
/// still full, an arbitrary key is dropped: no insert scans the whole map
/// under the lock more than once a second (#283).
const MAX_KEYS: usize = 100_000;

/// How often a full map may be swept for recovered keys.
const SWEEP_EVERY: Duration = Duration::from_secs(1);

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
    tats: Mutex<Tats>,
}

/// The theoretical arrival time of each key, and when the map was last swept.
#[derive(Debug, Default)]
struct Tats {
    map: HashMap<String, Instant>,
    last_sweep: Option<Instant>,
    /// Sweeps so far (for tests).
    sweeps: u64,
}

impl Tats {
    fn insert(&mut self, key: &str, tat: Instant, now: Instant) {
        if self.map.len() >= MAX_KEYS && !self.map.contains_key(key) {
            // A key whose TAT has passed is as good as absent.
            if self
                .last_sweep
                .is_none_or(|t| now.saturating_duration_since(t) >= SWEEP_EVERY)
            {
                self.map.retain(|_, t| *t > now);
                self.last_sweep = Some(now);
                self.sweeps += 1;
            }
            if self.map.len() >= MAX_KEYS
                && let Some(k) = self.map.keys().next().cloned()
            {
                self.map.remove(&k);
            }
        }
        self.map.insert(key.to_owned(), tat);
    }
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

    fn tats(&self) -> std::sync::MutexGuard<'_, Tats> {
        self.tats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Admit and charge one request for `key`, or say how long to wait.
    pub fn check(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let mut tats = self.tats();
        let tat = self.gcra.admit(tats.map.get(key).copied(), now)?;
        tats.insert(key, tat, now);
        Ok(())
    }

    /// Whether `key` may make one more request, without charging it.
    pub fn peek(&self, key: &str, now: Instant) -> Result<(), Duration> {
        self.gcra
            .admit(self.tats().map.get(key).copied(), now)
            .map(|_| ())
    }

    /// Charge `key` for one request, admitted or not (failed authentications).
    pub fn charge(&self, key: &str, now: Instant) {
        let mut tats = self.tats();
        let tat = tats.map.get(key).copied().map_or(now, |t| t.max(now)) + self.gcra.interval;
        tats.insert(key, tat, now);
    }
}

/// The key failed authentications are counted under: the address, or for
/// IPv6 its /64, the block one host or subscriber usually gets, so rotating
/// addresses inside it doesn't reset the count (#283). IPv4-mapped IPv6
/// addresses count as their IPv4 address.
#[must_use]
pub fn failure_key(ip: &str) -> String {
    match ip.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.to_string();
            }
            let s = v6.segments();
            let net = std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0);
            format!("{net}/64")
        }
        _ => ip.to_owned(),
    }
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

    /// How long a client at `ip` must wait because it has failed to
    /// authenticate too often lately, or `None` if it hasn't. Only a check:
    /// [`Limits::refuse_failures`] makes the refusal.
    #[must_use]
    pub fn failure_wait(&self, ip: &str) -> Option<Duration> {
        self.failures
            .as_ref()?
            .peek(&failure_key(ip), Instant::now())
            .err()
    }

    /// The `429` for a client at `ip` that must wait `wait` (counted in the
    /// metrics and logged once a minute).
    #[must_use]
    pub fn refuse_failures(&self, ip: &str, wait: Duration) -> ApiError {
        self.limited(
            "auth_failures",
            &failure_key(ip),
            wait,
            "too many failed authentications from this address",
        )
    }

    /// Refuse a client that has failed to authenticate too often lately.
    pub fn check_failures(&self, ip: &str) -> Result<(), ApiError> {
        match self.failure_wait(ip) {
            Some(wait) => Err(self.refuse_failures(ip, wait)),
            None => Ok(()),
        }
    }

    /// Count a failed authentication from `ip`.
    pub fn record_failure(&self, ip: &str) {
        if let Some(f) = &self.failures {
            f.charge(&failure_key(ip), Instant::now());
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
        assert_eq!(g.tats().map.len(), MAX_KEYS);
    }

    /// #283: a full map of keys that haven't recovered is swept at most once
    /// per interval, not on every new key.
    #[test]
    fn a_full_map_is_not_scanned_on_every_insert() {
        let g = Keyed::new(Gcra::new(1.0, 1).unwrap());
        let t0 = Instant::now();
        for i in 0..MAX_KEYS + 1_000 {
            g.check(&i.to_string(), t0).unwrap();
        }
        assert_eq!(g.tats().map.len(), MAX_KEYS);
        assert_eq!(
            g.tats().sweeps,
            1,
            "one sweep for 1,000 inserts into a full map"
        );
        // after the interval, a full map is swept again, and recovered keys go
        let later = t0 + SWEEP_EVERY + Duration::from_secs(1);
        g.check("new", later).unwrap();
        assert_eq!(g.tats().sweeps, 2);
        assert_eq!(g.tats().map.len(), 1, "every older key had recovered");
    }

    #[test]
    fn ipv6_failures_are_keyed_by_their_64() {
        assert_eq!(failure_key("203.0.113.7"), "203.0.113.7");
        assert_eq!(failure_key("2001:db8:1:2:3:4:5:6"), "2001:db8:1:2::/64");
        assert_eq!(failure_key("2001:db8:1:2::9"), "2001:db8:1:2::/64");
        assert_eq!(failure_key("::ffff:198.51.100.9"), "198.51.100.9");
        assert_eq!(failure_key("unknown"), "unknown");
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
