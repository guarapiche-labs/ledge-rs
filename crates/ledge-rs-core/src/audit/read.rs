//! Reading audit events back, filtered.

use serde_json::Value;

use crate::error::{Error, Result};
use crate::store::Store;

use super::format::parse_batch_key;
use super::time::format_utc_day;
use super::{AUDIT_PREFIX, MANIFEST_KEY};

/// Filter for reading audit events from the storage sink.
#[derive(Clone, Debug, Default)]
pub struct AuditFilter {
    /// Only events with `time >= since_ms` (Unix ms).
    pub since_ms: Option<i64>,
    /// Only events concerning this repository (`repo` field, or `admin` `subject`).
    pub repo: Option<String>,
    /// Only events of this kind (`ref`, `request` or `admin`).
    pub kind: Option<String>,
    /// Maximum number of most-recent matching events returned (0 means 200).
    pub limit: usize,
}

/// Read matching audit events from `<root>/_ledge/audit/`, ordered chronologically.
///
/// # Errors
/// Returns an error if listing or reading storage objects fails, or if a batch
/// contains malformed JSON.
pub async fn read_audit_events(store: &Store, filter: &AuditFilter) -> Result<Vec<Value>> {
    let min_day = filter.since_ms.map(format_utc_day);
    let mut keys = store.list(AUDIT_PREFIX).await?;
    keys.sort();
    let mut matched: Vec<(i64, usize, Value)> = Vec::new();
    let mut ordinal = 0usize;

    for key in keys {
        if key == MANIFEST_KEY {
            continue;
        }
        let Some((day, _, _)) = parse_batch_key(&key) else {
            continue;
        };
        if min_day.as_deref().is_some_and(|d| day < d) {
            continue;
        }
        let Some((bytes, _)) = store.get(&key).await? else {
            continue;
        };
        let text = std::str::from_utf8(&bytes).map_err(|e| Error::Corrupt {
            key: key.clone(),
            reason: format!("non-UTF-8 audit batch: {e}"),
        })?;
        for line in text.lines().filter(|l| !l.is_empty()) {
            let v: Value = serde_json::from_str(line).map_err(|e| Error::Corrupt {
                key: key.clone(),
                reason: format!("invalid JSON line: {e}"),
            })?;
            let kind = v.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "seal" {
                continue;
            }
            let time = v.get("time").and_then(Value::as_i64).unwrap_or(0);
            if filter.since_ms.is_some_and(|s| time < s) {
                continue;
            }
            if filter.kind.as_deref().is_some_and(|k| kind != k) {
                continue;
            }
            if let Some(r) = filter.repo.as_deref() {
                let in_repo = v.get("repo").and_then(Value::as_str) == Some(r)
                    || (kind == "admin" && v.get("subject").and_then(Value::as_str) == Some(r));
                if !in_repo {
                    continue;
                }
            }
            matched.push((time, ordinal, v));
            ordinal += 1;
        }
    }
    matched.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let limit = if filter.limit == 0 { 200 } else { filter.limit };
    if matched.len() > limit {
        matched.drain(..matched.len() - limit);
    }
    Ok(matched.into_iter().map(|(_, _, v)| v).collect())
}
