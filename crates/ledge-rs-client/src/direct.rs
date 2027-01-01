//! Direct reads from object storage (design 0028, #42): mode selection,
//! bounded commit-id URL caching, fallback backoff, streaming BLAKE3 checking,
//! and URL-redacting error/debug formatting.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures::{StreamExt as _, stream};
use ledge_rs_core::{ByteStream, CommitId, Error, Result};
use reqwest::header::HeaderValue;

/// Objects at or above this size use direct bucket reads in [`DirectReadMode::Auto`].
pub(crate) const DIRECT_MIN_BYTES: u64 = 1 << 20;
/// How long [`DirectReadMode::Auto`] stays on the server path after a bucket failure.
pub(crate) const FALLBACK_DURATION: Duration = Duration::from_mins(10);
/// Upper bound on cached URLs kept per client.
const MAX_CACHE_ENTRIES: usize = 4096;
/// Upper bound on URL lifetime accepted when caching.
const MAX_CACHE_TTL: Duration = Duration::from_hours(1);
/// Connect timeout for direct bucket requests (no total timeout, so large downloads can finish).
pub(crate) const BUCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Transient bucket `5xx` / `429` retry attempts before falling back in [`DirectReadMode::Auto`].
pub(crate) const BUCKET_TRANSIENT_RETRIES: u32 = 2;
/// Upper bound on wait time between transient bucket retries.
const MAX_BUCKET_RETRY_WAIT: Duration = Duration::from_secs(2);

/// How [`RemoteRepository`](crate::RemoteRepository) chooses between direct
/// bucket reads (`POST .../locations`) and streaming through `ledge-server`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DirectReadMode {
    /// Direct for objects of 1 MiB or more; smaller objects through the server.
    /// Falls back to the server for 10 minutes if the bucket is unreachable,
    /// refuses a fresh URL with `403`, or the server answers
    /// `direct-reads-unavailable`.
    #[default]
    Auto,
    /// Always read directly from the bucket, or return an error.
    Always,
    /// Always read through `ledge-server`.
    Never,
}

impl DirectReadMode {
    /// Canonical lowercase name (`"auto"`, `"always"`, `"never"`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    /// Parse `LEDGE_DIRECT_READ_MODE` when set, otherwise [`DirectReadMode::Auto`].
    pub fn from_env() -> Result<Self> {
        match std::env::var("LEDGE_DIRECT_READ_MODE") {
            Ok(v) if !v.trim().is_empty() => v.parse(),
            _ => Ok(Self::Auto),
        }
    }
}

impl fmt::Display for DirectReadMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DirectReadMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            _ => Err(Error::Invalid {
                what: "direct-read mode (expected auto, always or never)".into(),
                value: s.to_owned(),
            }),
        }
    }
}

/// One file returned by `POST /api/v1/repos/{repo}/refs/{ref}/locations`.
///
/// The `url` field may carry a bearer signature; [`fmt::Debug`] redacts it.
#[derive(Clone, PartialEq, Eq)]
pub struct LocatedFile {
    /// Repository-relative path.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// Hex BLAKE3 digest of the file's content.
    pub checksum: String,
    /// Presigned `GET` URL, or plain bucket URI when requested with `plain = true`.
    pub url: String,
}

impl fmt::Debug for LocatedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocatedFile")
            .field("path", &self.path)
            .field("size", &self.size)
            .field("checksum", &self.checksum)
            .field("url", &"<redacted>")
            .finish()
    }
}

/// Response from `POST /api/v1/repos/{repo}/refs/{ref}/locations`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locations {
    /// Commit id the ref resolved to.
    pub commit: CommitId,
    /// Expiration timestamp (Unix milliseconds) for signed URLs; `None` for plain URIs.
    pub expires_at_ms: Option<i64>,
    /// Files found at the ref, in request order.
    pub files: Vec<LocatedFile>,
    /// Requested paths absent at the ref, in request order.
    pub missing: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct CachedUrl {
    pub(crate) url: String,
    pub(crate) size: u64,
    pub(crate) checksum: String,
    pub(crate) reuse_until: Instant,
}

impl fmt::Debug for CachedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedUrl")
            .field("size", &self.size)
            .field("checksum", &self.checksum)
            .field("reuse_until", &self.reuse_until)
            .field("url", &"<redacted>")
            .finish()
    }
}

/// Shared direct-read state attached to a [`Client`](crate::Client).
#[derive(Debug)]
pub(crate) struct DirectState {
    pub(crate) mode: DirectReadMode,
    fallback_until: Mutex<Option<Instant>>,
    cache: Mutex<HashMap<(String, CommitId, String), CachedUrl>>,
}

impl DirectState {
    pub(crate) fn new(mode: DirectReadMode) -> Self {
        Self {
            mode,
            fallback_until: Mutex::new(None),
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn in_fallback(&self) -> bool {
        if self.mode != DirectReadMode::Auto {
            return false;
        }
        let mut guard = self
            .fallback_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *guard {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                *guard = None;
                false
            }
            None => false,
        }
    }

    /// Enter the 10-minute server fallback window in [`DirectReadMode::Auto`],
    /// logging one warning per transition (never logging any URL).
    pub(crate) fn enter_fallback(&self, reason: &str) {
        if self.mode != DirectReadMode::Auto {
            return;
        }
        let mut guard = self
            .fallback_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if guard.is_some_and(|until| now < until) {
            return;
        }
        *guard = Some(now + FALLBACK_DURATION);
        drop(guard);
        tracing::warn!(
            "direct reads unavailable ({reason}); falling back to server for {} min",
            FALLBACK_DURATION.as_secs() / 60
        );
    }

    pub(crate) fn cached(&self, repo: &str, commit: CommitId, path: &str) -> Option<CachedUrl> {
        let mut guard = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (repo.to_owned(), commit, path.to_owned());
        match guard.get(&key) {
            Some(entry) if Instant::now() < entry.reuse_until => Some(entry.clone()),
            Some(_) => {
                guard.remove(&key);
                None
            }
            None => None,
        }
    }

    pub(crate) fn cache_url(
        &self,
        repo: &str,
        commit: CommitId,
        file: &LocatedFile,
        expires_at_ms: i64,
        server_date: Option<&HeaderValue>,
    ) {
        let Some(reuse_until) = compute_reuse_until(expires_at_ms, server_date) else {
            return;
        };
        let mut guard = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_CACHE_ENTRIES {
            let now = Instant::now();
            guard.retain(|_, v| now < v.reuse_until);
            if guard.len() >= MAX_CACHE_ENTRIES {
                guard.clear();
            }
        }
        guard.insert(
            (repo.to_owned(), commit, file.path.clone()),
            CachedUrl {
                url: file.url.clone(),
                size: file.size,
                checksum: file.checksum.clone(),
                reuse_until,
            },
        );
    }

    pub(crate) fn evict(&self, repo: &str, commit: CommitId, path: &str) {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(repo.to_owned(), commit, path.to_owned()));
    }
}

/// Compute 80% of the signed URL's remaining lifetime as a monotonic `Instant`,
/// using the server's `Date` header when present to avoid client clock skew.
fn compute_reuse_until(expires_at_ms: i64, server_date: Option<&HeaderValue>) -> Option<Instant> {
    let base_ms = server_date
        .and_then(|v| v.to_str().ok())
        .and_then(parse_http_date_ms)
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        });
    let remaining_ms = expires_at_ms.saturating_sub(base_ms);
    if remaining_ms <= 0 {
        return None;
    }
    let ttl =
        Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(u64::MAX)).min(MAX_CACHE_TTL);
    // Keep URLs until 80% of their lifetime has elapsed.
    let reuse = ttl.mul_f64(0.8);
    if reuse.is_zero() {
        return None;
    }
    Some(Instant::now() + reuse)
}

/// Parse an RFC 9110 IMF-fixdate (e.g. `Sun, 06 Nov 1994 08:49:37 GMT`) into
/// Unix milliseconds without adding a date-parsing crate dependency.
fn parse_http_date_ms(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    // IMF-fixdate: <dow>, <dd> <Mon> <yyyy> <HH:MM:SS> GMT
    if parts.len() != 6 || parts[5] != "GMT" {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month: i64 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let mut hms = parts[4].split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let min: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.parse().ok()?;
    if hms.next().is_some()
        || !(1970..=9999).contains(&year)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse (`days_from_civil`).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era
        .checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)?;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + min * 60 + sec)?;
    secs.checked_mul(1000)
}

/// Wrap `inner` so the full stream's BLAKE3 digest is verified incrementally
/// in constant memory. Yields [`Error::Corrupt`] at EOF on mismatch.
pub(crate) fn verify_blake3_stream(
    inner: ByteStream,
    expected_hex: String,
    path: String,
) -> ByteStream {
    let state = (inner, blake3::Hasher::new(), expected_hex, path, false);
    stream::unfold(
        state,
        |(mut inner, mut hasher, expected, path, done)| async move {
            if done {
                return None;
            }
            match inner.next().await {
                Some(Ok(chunk)) => {
                    hasher.update(&chunk);
                    Some((Ok(chunk), (inner, hasher, expected, path, false)))
                }
                Some(Err(e)) => Some((Err(e), (inner, hasher, expected, path, true))),
                None => {
                    let got = hasher.finalize().to_hex();
                    if got.as_str() == expected {
                        None
                    } else {
                        let err = Error::Corrupt {
                            key: path.clone(),
                            reason: format!("checksum mismatch: expected {expected}, got {got}"),
                        };
                        Some((Err(err), (inner, hasher, expected, path, true)))
                    }
                }
            }
        },
    )
    .boxed()
}

/// Convert a bucket `reqwest::Error` into [`Error::Remote`] with its URL stripped.
pub(crate) fn bucket_transport_err(e: reqwest::Error) -> Error {
    Error::Remote {
        status: e.status().map_or(0, |s| s.as_u16()),
        kind: "direct-read-failed".into(),
        detail: e.without_url().to_string(),
    }
}

/// Convert a non-success bucket HTTP status into a sanitized [`Error::Remote`].
pub(crate) fn bucket_status_err(status: reqwest::StatusCode, detail: &str) -> Error {
    Error::Remote {
        status: status.as_u16(),
        kind: "direct-read-failed".into(),
        detail: detail.to_owned(),
    }
}

/// Build the HTTP client used for direct object-storage requests.
///
/// Sets a short connect timeout so silently dropped firewall traffic falls
/// back quickly, without imposing a total request timeout that would cut off
/// large downloads.
pub(crate) fn build_bucket_http(connect_timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("ledge-rs-client/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(connect_timeout)
        .build()
        .map_err(bucket_transport_err)
}

/// Delay before retrying a transient bucket `5xx` or `429` response.
pub(crate) fn bucket_retry_wait(resp: &reqwest::Response, attempt: u32) -> Duration {
    if let Some(secs) = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Duration::from_secs(secs).min(MAX_BUCKET_RETRY_WAIT);
    }
    let base = Duration::from_millis(100u64 << attempt).min(MAX_BUCKET_RETRY_WAIT);
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos())
        .wrapping_add(attempt.wrapping_mul(7_919))
        % 50;
    (base + Duration::from_millis(u64::from(jitter))).min(MAX_BUCKET_RETRY_WAIT)
}

/// Collect a whole object body from `inner` while verifying its BLAKE3 digest.
pub(crate) async fn collect_verified(
    mut inner: ByteStream,
    expected_hex: &str,
    path: &str,
) -> Result<Bytes> {
    let mut buf = Vec::new();
    let mut hasher = blake3::Hasher::new();
    while let Some(chunk) = inner.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        buf.extend_from_slice(&chunk);
    }
    let got = hasher.finalize().to_hex();
    if got.as_str() != expected_hex {
        return Err(Error::Corrupt {
            key: path.to_owned(),
            reason: format!("checksum mismatch: expected {expected_hex}, got {got}"),
        });
    }
    Ok(Bytes::from(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parses_and_formats() {
        assert_eq!(
            "auto".parse::<DirectReadMode>().unwrap(),
            DirectReadMode::Auto
        );
        assert_eq!(
            "ALWAYS".parse::<DirectReadMode>().unwrap(),
            DirectReadMode::Always
        );
        assert_eq!(
            "never".parse::<DirectReadMode>().unwrap(),
            DirectReadMode::Never
        );
        assert!("bogus".parse::<DirectReadMode>().is_err());
        assert_eq!(DirectReadMode::Auto.to_string(), "auto");
    }

    #[test]
    fn located_file_debug_redacts_url() {
        let f = LocatedFile {
            path: "a.parquet".into(),
            size: 10,
            checksum: "abc".into(),
            url: "https://bucket.example/data/00/x?X-Amz-Signature=SECRET123".into(),
        };
        let dbg = format!("{f:?}");
        assert!(dbg.contains("<redacted>"), "{dbg}");
        assert!(!dbg.contains("SECRET123"), "{dbg}");
        assert!(!dbg.contains("https://"), "{dbg}");
    }

    #[test]
    fn http_date_parses_imf_fixdate() {
        assert_eq!(parse_http_date_ms("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date_ms("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777_000)
        );
        assert_eq!(parse_http_date_ms("not a date"), None);
    }

    #[tokio::test]
    async fn streaming_blake3_catches_corruption_at_eof() {
        let payload = Bytes::from_static(b"hello world");
        let good = blake3::hash(&payload).to_hex().to_string();
        let p = payload.clone();
        let ok_stream: ByteStream = stream::once(async move { Ok(p) }).boxed();
        let out = collect_verified(ok_stream, &good, "p").await.unwrap();
        assert_eq!(out, payload);

        let bad_stream: ByteStream =
            stream::once(async { Ok(Bytes::from_static(b"tampered!!!")) }).boxed();
        let err = collect_verified(bad_stream, &good, "p").await.unwrap_err();
        assert!(matches!(err, Error::Corrupt { key, .. } if key == "p"));
    }

    #[tokio::test]
    async fn bucket_http_has_no_total_request_timeout() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let mut seen = Vec::new();
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
            }
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello",
            )
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            sock.write_all(b"world").await.unwrap();
        });

        let client = build_bucket_http(Duration::from_millis(50)).unwrap();
        let body = client
            .get(format!("http://{addr}/obj"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(body, Bytes::from_static(b"helloworld"));
        server.await.unwrap();
    }
}
