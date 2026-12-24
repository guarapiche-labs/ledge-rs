//! Dates for audit keys and `--since` (UTC, no time zone database).

use crate::error::{Error, Result};

pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Format Unix milliseconds as a proleptic Gregorian UTC `YYYY-MM-DD` string
/// (Howard Hinnant's civil-from-days algorithm).
#[must_use]
pub fn format_utc_day(time_ms: i64) -> String {
    let z = time_ms.div_euclid(86_400_000) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

/// Parse a `since` specification (`24h`, `30m`, `7d`, `90s`, `YYYY-MM-DD`, or
/// Unix milliseconds) relative to `now_ms`.
///
/// # Errors
/// Returns [`Error::Invalid`] if `spec` does not match any supported format.
pub fn parse_since_ms(spec: &str, now_ms: i64) -> Result<i64> {
    let s = spec.trim();
    if let Ok(ms) = s.parse::<i64>() {
        return Ok(ms);
    }
    if let Some((y, m, d)) = parse_yyyy_mm_dd(s) {
        return Ok(days_from_civil(y, m, d) * 86_400_000);
    }
    for (suffix, unit_ms) in [
        ("ms", 1_i64),
        ("s", 1_000),
        ("m", 60_000),
        ("h", 3_600_000),
        ("d", 86_400_000),
    ] {
        if let Some(num) = s.strip_suffix(suffix)
            && let Ok(n) = num.parse::<i64>()
            && n >= 0
        {
            return Ok(now_ms.saturating_sub(n.saturating_mul(unit_ms)));
        }
    }
    Err(Error::Invalid {
        what: "since (e.g. 24h, 30m, 7d, YYYY-MM-DD, or unix ms)".into(),
        value: spec.to_owned(),
    })
}

pub(super) fn parse_yyyy_mm_dd(s: &str) -> Option<(i64, u32, u32)> {
    let mut parts = s.split('-');
    let y: i64 = parts.next().filter(|p| p.len() == 4)?.parse().ok()?;
    let m: u32 = parts.next().filter(|p| p.len() == 2)?.parse().ok()?;
    let d: u32 = parts.next().filter(|p| p.len() == 2)?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

pub(super) fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400).cast_unsigned();
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe.cast_signed() - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_day_and_since_roundtrip() {
        assert_eq!(format_utc_day(0), "1970-01-01");
        assert_eq!(format_utc_day(951_782_400_000), "2000-02-29");
        let ms = parse_since_ms("2026-12-20", 0).unwrap();
        assert_eq!(format_utc_day(ms), "2026-12-20");
        assert_eq!(parse_since_ms("24h", 100_000_000).unwrap(), 13_600_000);
        assert_eq!(parse_since_ms("1500", 99_999).unwrap(), 1_500);
        assert!(parse_since_ms("nonsense", 0).is_err());
    }
}
